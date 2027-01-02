use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use protocol::ToolSpec;
use skills::{prepare_skill_call, InvocationSource, PreparedSkillCall, SkillCatalog};

use crate::deferred::{
    plan_surface, render_deferred_tools_reminder, DeferredToolSummary, ToolSurfacePlan, ToolsConfig,
};
use crate::dispatch::ErasedTool;
use crate::rules::{accesses_for_with_home, ToolAccess};
use crate::subagents::ToolScope;
use crate::tool::{ToolContext, ToolRunResult};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    #[error("invalid tool arguments: {message}")]
    InvalidArguments { message: String },
    #[error("unsupported access metadata: {message}")]
    UnsupportedAccess { message: String },
    #[error("{}", crate::implementations::load_skill::render_model_skill_error(.0))]
    Skill(#[from] skills::SkillError),
}

#[derive(Debug, Clone)]
pub enum PreparedInvocation {
    ToolArgs(serde_json::Value),
    Skill(PreparedSkillCall),
}

#[derive(Debug, Clone)]
pub struct PreparedAccess {
    pub accesses: Vec<ToolAccess>,
    pub invocation: PreparedInvocation,
}

const MAX_TOOL_NAME_LEN: usize = 64;

/// Host-assigned identity. MCP fingerprints are for in-memory grant matching only.
#[derive(Clone, PartialEq, Eq)]
pub enum ToolOrigin {
    Builtin,
    Mcp {
        server: String,
        tool: String,
        config_fingerprint: String,
    },
    SkillLoader,
}

impl fmt::Debug for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => write!(f, "Builtin"),
            Self::SkillLoader => write!(f, "SkillLoader"),
            Self::Mcp { server, tool, .. } => f
                .debug_struct("Mcp")
                .field("server", server)
                .field("tool", tool)
                .finish_non_exhaustive(),
        }
    }
}

impl fmt::Display for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => write!(f, "builtin"),
            Self::SkillLoader => write!(f, "skill_loader"),
            Self::Mcp { server, tool, .. } => write!(f, "{server}__{tool}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationAccess {
    Builtin,
    Mcp,
    Skill { catalog: Arc<SkillCatalog> },
}

#[derive(Clone)]
pub struct RegisteredTool {
    pub tool: Arc<dyn ErasedTool>,
    pub origin: ToolOrigin,
    pub access: RegistrationAccess,
}

impl fmt::Debug for RegisteredTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredTool")
            .field("id", &self.tool.id())
            .field("origin", &self.origin)
            .field("access", &self.access)
            .finish()
    }
}

impl RegisteredTool {
    pub fn prepare_access(
        &self,
        cwd: &Path,
        args: serde_json::Value,
    ) -> Result<PreparedAccess, PrepareError> {
        self.prepare_access_with_home(cwd, None, args)
    }

    pub fn prepare_access_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        args: serde_json::Value,
    ) -> Result<PreparedAccess, PrepareError> {
        self.tool
            .validate_preflight(&args)
            .map_err(|message| PrepareError::InvalidArguments { message })?;
        if self.origin == ToolOrigin::Builtin && self.tool.id() == "spawn_agent" {
            serde_json::from_value::<crate::SpawnAgentArgs>(args.clone())
                .map_err(|e| e.to_string())
                .and_then(|request| request.validate_request())
                .map_err(|message| PrepareError::InvalidArguments { message })?;
        }
        match (&self.origin, &self.access) {
            (ToolOrigin::Mcp { server, tool, .. }, RegistrationAccess::Mcp) => Ok(PreparedAccess {
                accesses: vec![ToolAccess::Mcp {
                    server: server.clone(),
                    tool: tool.clone(),
                }],
                invocation: PreparedInvocation::ToolArgs(args),
            }),
            (ToolOrigin::Builtin, RegistrationAccess::Builtin) => Ok(PreparedAccess {
                accesses: accesses_for_with_home(cwd, session_home, self.tool.id(), &args),
                invocation: PreparedInvocation::ToolArgs(args),
            }),
            (ToolOrigin::SkillLoader, RegistrationAccess::Skill { catalog }) => {
                prepare_skill_access(catalog, session_home, args)
            }
            _ => Err(PrepareError::UnsupportedAccess {
                message: format!("origin/access mismatch for {}", self.tool.id()),
            }),
        }
    }
}

fn prepare_skill_access(
    catalog: &Arc<SkillCatalog>,
    session_home: Option<&Path>,
    args: serde_json::Value,
) -> Result<PreparedAccess, PrepareError> {
    let parsed: crate::implementations::load_skill::LoadSkillArgs = serde_json::from_value(args)
        .map_err(|err| PrepareError::InvalidArguments {
            message: err.to_string(),
        })?;
    let prepared = prepare_skill_call(
        Arc::clone(catalog),
        &parsed.name,
        &parsed.args,
        InvocationSource::Model,
    )
    .map_err(|err| {
        let enriched = crate::implementations::load_skill::enrich_model_skill_error(
            err,
            &parsed.name,
            catalog,
        );
        match enriched {
            skills::SkillError::NotFound(msg) => skills::SkillError::NotFound(
                crate::paths::scrub_home_dir_text_with_mode(&msg, session_home, true),
            ),
            other => other,
        }
    })?;
    Ok(PreparedAccess {
        accesses: vec![ToolAccess::Read(Some(prepared.path.clone()))],
        invocation: PreparedInvocation::Skill(prepared),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    #[error("duplicate tool name: {name}")]
    DuplicateName { name: String },
    #[error("invalid tool name: {name}")]
    InvalidName { name: String },
    #[error("invalid tool origin: {name}")]
    InvalidOrigin { name: String },
    #[error("stale tool catalog generation: current {current}, attempted {attempted}")]
    StaleGeneration { current: u64, attempted: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolLookupError {
    /// Tool is visible in declared surface or registered in runtime, but blocked by `ToolScope`.
    Disallowed { name: String },
    /// Tool was declared (e.g. inherited MCP/skill), allowed by `ToolScope`, but is absent after refresh.
    Unavailable { name: String },
    /// Tool is neither declared nor registered.
    Unknown { name: String },
}

impl fmt::Display for ToolLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disallowed { name } => {
                write!(f, "tool '{name}' is not allowed in this agent session")
            }
            Self::Unavailable { name } => {
                write!(f, "tool '{name}' is currently unavailable in this session")
            }
            Self::Unknown { name } => write!(f, "unknown tool: {name}"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolSnapshot {
    pub generation: u64,
    tools: BTreeMap<String, RegisteredTool>,
    scope: ToolScope,
    tools_config: ToolsConfig,
    inherited_declared_names: Option<Arc<BTreeSet<String>>>,
    // Only the three built-in task declarations can be pinned here. Preserve
    // the verified child projection across registry and review refreshes.
    pub(crate) inherited_task_specs: Arc<[ToolSpec]>,
    surface_cache: Arc<OnceLock<ToolSurfacePlan>>,
}

/// Match the entire historical declaration, including its provider schema and guidance.
pub fn matches_legacy_bash(spec: &ToolSpec) -> bool {
    spec.name == "bash" && {
        let digest = bash_digest(spec);
        BASH_DECLARATIONS
            .iter()
            .any(|family| family.prior.contains(&digest.as_str()))
    }
}

fn bash_digest(spec: &ToolSpec) -> String {
    use sha2::{Digest, Sha256};
    let mut value = serde_json::to_value(spec).expect("serializable tool declaration");
    value.sort_all_objects();
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}

// Canonical full-declaration digests. Keep backend families separate so a
// deferred catalog cannot authorize a different shell. Within each family,
// current covers waking/quiet interactive roots, headless root and child.
struct BashDeclarations {
    prior: &'static [&'static str],
    current: &'static [&'static str],
}

const BASH_DECLARATIONS: &[BashDeclarations] = &[
    // Native /bin/bash
    BashDeclarations {
        prior: &[
            // Pre-detach and previously migrated declarations
            "6a0406797807aabb58c230df1d45e61159a1b8fd24cce2e606206b8a42849b97",
            "72a93bbbcbd3b165e24fb89a5f430d3ed94da9c07d8db8b8870888efce6b9265",
            "6cc77dd3e4ba7ff09318fdbd19101b70048ca03235f6c014a7a47455bb4ff8af",
            "a6fd5599e663f1cb30a030c201085a4233cdc162c83162b1222fbdd351ad58a9",
            "8601af2b16277a9e43aec4fbc003802789fa007eba6514d45ed74034ba51fbba",
            // Conditional schema
            "714b7f707a2698334e28fc310263c247c7e59b85cc316f6eda2f362dd57f97e8",
            "2a09d94c595bffbb83c28b3ae32dbb375524d5527095a3e3e3e2a12d67eacca0",
            // 4620d303
            "da7b7bc25a570d17b142159481ccbd1ae79b15fed13b1b0e96f2bb11bac52b74",
            "9d6ed71ae012838815aaee36f9b61775f6668ad20423d1974c37046506a7a49f",
            "7aedd895c2b307dc58162413f8f92bd1a12b453284a392f88ba31cf757452acc",
            // 30-second default before retirement
            "a68a36c3f5523a39060f20e43190d57c1c9e52d2a3c917304a97495238f73fab",
            "3c6e4b40f87282e35946edb9a4601b8c5ccad510d98a9bb2849b8bf9912a31b7",
            "7bf33d40ad68da3d04a79fc98c6dece186f6274e42e7dd3de1892fc8c35e6574",
            // Last declarations before host-authorized service handoff
            "74cfb2435ad5a2fae8884e562bc0cfc6859fcbcf60ae91daa585b1614b765d6e",
            "062c3bc94d6ee2beccc8abcb50d267e2c2d999ea01656ab05cd9b465f72651df",
            "4e777d0a6bb6f99608a52a71b84123431ec4d1fc0e8b04630d697de633864e88",
            // Guidance before explicit host opt-in
            "a28edf4f3c07856ea047be3510a2e20daef5755ea5dcea27bc3d0a6569d36523",
            "0deca765a725f5ecf718bf99c1587940c3f63e941fdde15aa0824f4ae12ff9a8",
            "604f71c517ed9f5c8d81c46174c88ee3d0823566bf813418ce2ccc8b8aecf01c",
            // c390d0a7 with both values of the former host switch
            "db531f948497d9db7d253c73de1657fbab337120a7eb31551ffff94203afe627",
            "d8c5b9b7d1bc19e61f050aa0034b46a4a23e856cd9c6698dd5958941e17e7c45",
            "6d68f16bf434c76b464f293f6faca39e234d8a1974ce9f97f6131e8b2b7b2b99",
            "9fadb4aac0eec2bfe73f86a022986c6bedbac6d2b52ea50807ddefe344a906fa",
            "91f989644d05667d08fd0ad330a938f9b8868a07632661fb07f0b919d9765380",
            "5a2ca0aba2c1ad17cf6e0d1bf2900765500b8a20b9ebcf9f91d84b6961cc5dcd",
            "22def0b7a94833e19a2093608d811c2b04c170f6ece0d885200dcfcf87020395",
            "2b81e578f3b1ffc85b3e9b1868ce03b29ce55cd817d0884bb5812b911027973d",
            // 0.2.0 declarations before prompt compaction
            "d9fcbc3b103b6fc30eec41851a31428736401462a0cd60fa43b421faa8d5ceae",
            "06a54eccf7e476bdb80ec66121e9c5cc328e0a1f7ffc4a27a1c72a1db832fa60",
            "5e6c3cab72014abf8c85865bc6e59099536fbdd3b29cd654401bb0cd041d9ba0",
            "5719a66fdd3eda0de7f6f9d822c7739ca5f329ff8eabfd88eb07723cf8b04829",
            // Before the timeout cap was documented in the parameter schema.
            "b6bea029260ea7e2ede3fe94292d88853d883015a79d299c82811e4057e7e939",
            "dbdd2ad02830dc7485015d4cfe87cbfb4e0a5891ec3a2940bf2372b6ee69af91",
            "4f35b8d5c2ed4a49bb3fa1708cac512baffd22de2eee81268e8c7d4dd0cba66f",
            "81a339ffca4bb9594b58d34ea69efa4b8f63409cd4c6fdd313ab1e8cf87811fc",
        ],
        current: &[
            "c0e6913470b67fd2f090ea13c2a51b548e6745498e5cea8e962a6cffde2d2fe9",
            "def5acefc8ecabe81e8017095fb8da607b798b3b1001ea0480eca92e0974aa9f",
            "1fab03d492472c03180271ef7bf71fa0a6b1cd30dd61b65478253bafb42f489f",
            "16639310e9416e128c2b0d9b81013f3e7fbb12db43580b87652d4040c4868461",
        ],
    },
    // POSIX /bin/sh
    BashDeclarations {
        prior: &[
            // Conditional schema
            "6f0a80c1dd6a148fd291739ce77d37e44bf9bcff2beaa7e40fee23ef7f76c3e7",
            "0a35eb9a9eaf619d0a58816b1b8646a274c9cb10cb47b73247a5fe9f291a09a9",
            // 4620d303
            "94496a018dab0d7caf799db56226e3ee01bcb3f67d505701e3f9fe4188b9b26e",
            "ba16049771c28bc94c0e45a01865ea6802164a197004a3f225f78ff932a26211",
            "f765e510e8cd1a78f03228df9aceb0c55691b82ac834acd7e330aaf976bb02df",
            // 30-second default before retirement
            "c2ceec4b5d368590293c0fb15e14773e19093c0b6c52164730d5c40a32973001",
            "0ef7f59b45a47cae882b1c662098d9edd6e9ca25ffbaf454129cf9e8ae52f2bf",
            "ad189af50aca78e09c4de2767f36c0b274d992122bcf8bc1dd017eaf52051dfe",
            // Last declarations before host-authorized service handoff
            "a1422b18aa68ad650583c25eddff98339378bbb43486b401d16801f2b69f4c3d",
            "f161d67b5ac3782a5d68b03b18c001a7d0bd0588b8f03c5801066d72b1c9723d",
            "c10e902500e9c1b5cb221889b711274e5c1ef8a3d28019103caf28917bf71888",
            // Guidance before explicit host opt-in
            "729b056e190a5ebf1ab782e74546bf1c0fc53c4aba2e126b20206d156ea4837a",
            "3a937cb81b5fa5c6e0b4dbed5734117e88c3987a50ee93c226e417f5ecc517fa",
            "b8066984fa5ae964f149ccb06a5f7b72490f64cde81061925cf6cd820659d16d",
            // c390d0a7 with both values of the former host switch
            "17ebbf84996bc6e0d6e123f3bf3bb09557edfb2736b9360fd103c3ed486b9733",
            "67c7f8cf31aef8c07cd4e0b5e07c19709ee12060d7032acf766931ba7b220341",
            "c822fbec41c6f0f16e5acd3ec004ac184905e8646c3d83224326ba6909f87b14",
            "10b22858d0b276ff6e52895194593ad45c8c6243ca2fa03e0ad94c91f44a9f35",
            "ccf8ab30477b2364031a96981c2b71445884d31b2c6f8596e1b36cdee52a61e2",
            "f6d0db7ecc79573c05216e6529934758f1c20845e5d4ebbff6a7852058391824",
            "5e8a3ce6b6bf3b9943e1699c5c205ee4b11be32d4ddc5e5c6b25313a30e6ba0c",
            "ccf5e51494773718e8f624dcc5a8bbc849f4be3e928f21d0ea5d747cccbc7816",
            // 0.2.0 declarations before prompt compaction
            "a57f2fea6a95739e23fd9832e723b16edd73eb13628466b310c5d5ccb80dfd79",
            "86e3dbc35e212cabd4b54dc39686b9d90869f59eb1a1067ed355a6b4b40eb5ca",
            "525c53867c623bb7757c86672112ca341ac9af7aa6d8791e0bb0a5b038b5732e",
            "6c9151e509bba6252e6ec26deada30cc299fc1ed2f86a7dabb821c53b43e7f80",
            // Before the timeout cap was documented in the parameter schema.
            "fb6957c35ae5f2a3141933efbbc7c17304ab96af11649ed26e3ec3b188dc1e43",
            "b7799f9eab16ad8f873dbdd3e861976ed275e8d4fbbc74bd9e92771a2a355d0f",
            "bae73057cf747e3018bfb8e8cfeb282f25d443094d9c8522da2c3fb3cf844a3b",
            "3016ff23019ccbe3b3ce5cd2abdb775ffd55d05ede100ce2c2ec0c45eb2b9a93",
        ],
        current: &[
            "a77340ed53a30d4328a7b104dea7af6601ccd8c7b45e459960aadb9c1d3ee85f",
            "96396ae8810b425a9395df7b6ef3afdc23539d48c3ce10872429aaf9a338772f",
            "5711e3337908ecbe67ee1e559f7a2af79cffef665f547e35091fb0479efe8860",
            "19866e81a248159c3e78eec6356c2ba0ec83e6c8802bcd3fede30412f9f3dd76",
        ],
    },
    // Unspecified host shell
    BashDeclarations {
        prior: &[
            // Conditional schema
            "17f3ee0f16420b0d9d30d997334e539256d9508ce45694f2805379acdf5c5c54",
            "cbe3fb2b384fa80bb762f9758666ea6d2e0f41d7ee0240390e4cd1c7dd05f7df",
            // 4620d303
            "b3ffe560993204c317c18ca5b562ed66eb740c81dc53246041002acee7c54386",
            "db85cda2bb0b7e3068ddc9093a1674e90e9c47ea9fed5cf67de15b8737b3df0d",
            "73bfcee4f3625ae1c83bf53ead33c7425684db6e21d10b697fe8e5e1094f87cd",
            // 30-second default before retirement
            "2d2e9cd5447a4238b932cf36074de26509416c8f6d0c58a85247c348c56a8009",
            "deb9226b87bbe79381b49f96c2859abaf0fff67b9938690352a900feb87ad1cb",
            "e494f18f74c7de5280dc1b737805e5a1696f231085b4bd40be720f8303e5d35c",
            // Last declarations before host-authorized service handoff
            "547f18fcdd0fada690ae89686fdcdfc6a4e73e4d825cd8e26ea6f45c716f6bb9",
            "47d0d95af99433d2efb4435235c1152182995d6c5c10317925237da33cfe444d",
            "909d748d78bcff8585eb01debc2c273855e61c784cf680edc33ee3f11d39281d",
            // Guidance before explicit host opt-in
            "80fcbcb380fc5febfd3e90de28444680c74a388a0e3ddf276ac2f21bbc10ade9",
            "a96ccab71d0e44f78adb59e5c431e7027db27f90160eb55b9da55e07397f46c4",
            "c4ba2e746038a2ce0705a546eecc1ff0411adea9677474d11f9935d6acc31b29",
            // c390d0a7 with both values of the former host switch
            "0e49418e376d34b8c09afed6e8a389702d3f1439e8237c0ea5214e37031df321",
            "990d57e88ae0bc2e0fd98a4d36f56927c6a1b7fb50337e5a24bfe4536942c968",
            "3b44ddc3222913dc5cffe0490a628874641877ff6dd66dbcd2ae5c8f152b52df",
            "8551c98ac0482bf5745bc23d09d502124d0d2a9011448e1859d6590e09098273",
            "ddcda8f2193e19b8caba0912ad3d9d0aa55e3b4e7f871ce8cf54957ee1e7c803",
            "ff1e9d2dd06a9782451e28cd0740c9b6f1e3faf11ba781058e82d9b3b729857a",
            "f96976c21eb187a9c1096a6d5dabe0bb7c874425ed615c1dba448d5e68d95e0d",
            "ee8ecc9b9338adce1d969af6b123734f5fade373947b0bc5d5baac13bd4a89c8",
            // 0.2.0 declarations before prompt compaction
            "caf49baf27755502aa72c3cf9daef12f561d0d70324c44bec74de006d7d9762c",
            "e5fd33d78f9060347096ea7c026b4ff87d9b7a6a269a9734153581143690349f",
            "fe89f4f85df3ecf02a7b204f8b2fbc5d49d847e43b304fa718f1081d8bfc1f9f",
            "55db24dc9bb8f79f60e06d9b7dd322354204778d6beb35781da206c58271377b",
            // Before the timeout cap was documented in the parameter schema.
            "abb639ed0c6e6687372fc90631f71d02c16cb53921f86fe300a0ece4f5c9bca5",
            "f96506e33e1cd8bbc43cfb550684dc7db381286be3c1cbac8f48f0e6d9621b4b",
            "f40ef0dfde4e3555c2b8335892b455f218708399c673b1ab257b4f320d955840",
            "6ea6c00fe643c5849f6b70023b609aaef566a3a75cb18ba0c3faa3d03a56044f",
        ],
        current: &[
            "2c69a70dfe9ae31b0938543f9b8b139221f70ea3cbbca4edb3650005724d2fd8",
            "4ae305ae0ea5fa51b5dd2979918808d1bbd9db76d7f13cf766ca8a51646aefd0",
            "9ce06c2730669da9c0453c46b32e49d049c15a48924ae324fae804eb5bc2f8c8",
            "3af3b9797c6e935d23bb637ea67c6278fbae207ba7788348ae764dd8caac5b6d",
        ],
    },
];

impl ToolSnapshot {
    /// Accept only exact host declarations from the same backend family.
    pub fn compatible_bash_declarations(prior: &str, current: &str) -> bool {
        BASH_DECLARATIONS.iter().any(|family| {
            (family.prior.contains(&prior) || family.current.contains(&prior))
                && family.current.contains(&current)
        })
    }

    /// Recognize an exact current declaration in an origin-less saved fork.
    pub fn current_bash_declaration(digest: &str) -> bool {
        BASH_DECLARATIONS
            .iter()
            .any(|family| family.current.contains(&digest))
    }

    /// Caller checks provenance. Never widen the child's execution scope.
    pub fn migrate_verified_bash(&self, spec: &mut ToolSpec) {
        // Full-history forks preserve current parent declarations byte-for-byte.
        // The child's live bridge and boundary enforce its effective scope.
        if !matches_legacy_bash(spec) {
            return;
        }
        let Some(entry) = self
            .tools
            .get("bash")
            .filter(|e| e.origin == ToolOrigin::Builtin)
        else {
            return;
        };
        let current = entry.tool.definition();
        // A restricted host may narrow a verified legacy declaration to foreground.
        if current.parameters["properties"]
            .get("block_until_ms")
            .is_none()
            || Self::compatible_bash_declarations(&bash_digest(spec), &bash_digest(&current))
        {
            *spec = current;
        }
    }

    pub fn tools_config(&self) -> &ToolsConfig {
        &self.tools_config
    }

    pub fn with_tools_config(&self, config: ToolsConfig) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope: self.scope.clone(),
            tools_config: config.normalized(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_inherited_declared_names(&self, names: Option<BTreeSet<String>>) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: names.map(Arc::new),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn inherited_declared_names(&self) -> Option<&BTreeSet<String>> {
        self.inherited_declared_names.as_deref()
    }

    pub fn scope_allowed_tools(&self) -> impl Iterator<Item = (&str, &RegisteredTool)> {
        self.tools
            .iter()
            .filter(|(name, _)| self.scope.allows(name))
            .map(|(name, registered)| (name.as_str(), registered))
    }

    pub fn is_bridge_available(&self) -> bool {
        self.contains("tool_search") && self.contains("tool_call")
    }

    pub fn is_permission_deferred(&self, name: &str) -> bool {
        let Some(registered) = self.get(name) else {
            return false;
        };
        self.tools_config
            .is_permission_deferred(name, registered.tool.always_load())
    }

    pub fn project_tool_call_classifier_input(
        &self,
        args: &serde_json::Value,
    ) -> crate::tool::ClassifierProjection {
        crate::classifier_input::project_tool_call_classifier_input(self, args)
    }

    pub(crate) fn plan_surface(&self) -> &ToolSurfacePlan {
        self.surface_cache.get_or_init(|| plan_surface(self))
    }

    pub fn definitions(&self) -> Vec<ToolSpec> {
        self.plan_surface().active_specs.clone()
    }

    /// Upgrade obsolete built-in declarations in an in-memory full-history fork.
    /// Keep the inherited set and order, including declarations restricted in the
    /// child. Execution still goes through resolve_allowed and the child's scope.
    pub fn migrate_inherited_declarations(&self, specs: &mut [ToolSpec]) {
        for spec in specs {
            let props = &spec.parameters["properties"];
            let legacy = match spec.name.as_str() {
                "read_file" => ["target_file", "byte_offset", "byte_limit"]
                    .iter()
                    .any(|key| props.get(*key).is_some()),
                "list_dir" => props.get("target_directory").is_some(),
                "write_file" => props.get("path").is_some(),
                "ask_user" => props.get("question").is_some() || props.get("schema").is_some(),
                // The fork surface handles these only after verifying provenance.
                "bash" | "kill_task" | "get_task_output" => continue,
                "grep" => ["-B", "-A", "-C"]
                    .iter()
                    .any(|key| props.get(*key).is_some()),
                "todo_write" => props.get("merge").is_some(),
                _ => false,
            };
            if legacy {
                if let Some(entry) = self
                    .tools
                    .get(&spec.name)
                    .filter(|entry| entry.origin == ToolOrigin::Builtin)
                {
                    *spec = entry.tool.definition();
                }
            }
        }
    }

    pub fn hidden_deferred_names(&self) -> BTreeSet<String> {
        if let Some(declared) = &self.inherited_declared_names {
            return self
                .scope_allowed_tools()
                .filter(|(name, _)| {
                    !declared.contains(*name) && !matches!(*name, "tool_search" | "tool_call")
                })
                .map(|(name, _)| name.to_string())
                .collect();
        }
        self.plan_surface().hidden_deferred.clone()
    }

    /// Names of all tools callable in this session, either directly or via `tool_search` + `tool_call`.
    pub fn callable_tool_names(&self) -> BTreeSet<String> {
        if self.is_bridge_available() {
            self.scope_allowed_tools()
                .map(|(name, _)| name.to_string())
                .collect()
        } else {
            self.definitions()
                .into_iter()
                .map(|spec| spec.name)
                .collect()
        }
    }

    pub fn is_deferred_and_hidden(&self, name: &str) -> bool {
        if let Some(declared) = &self.inherited_declared_names {
            return self.scope.allows(name)
                && self.tools.contains_key(name)
                && !declared.contains(name)
                && !matches!(name, "tool_search" | "tool_call");
        }
        self.plan_surface().hidden_deferred.contains(name)
    }

    pub fn deferred_summaries(&self) -> Vec<DeferredToolSummary> {
        self.plan_surface().deferred_summaries.clone()
    }

    pub fn dropped_without_bridge(&self) -> BTreeSet<String> {
        self.plan_surface().dropped_without_bridge.clone()
    }

    pub fn render_deferred_tools_reminder(&self) -> String {
        render_deferred_tools_reminder(self)
    }

    /// A fresh tool_search review cannot authorize a different inherited tool.
    /// Bash also depends on both management tools retaining their declarations.
    pub(crate) fn matches_inherited_tasks(&self, name: &str) -> bool {
        !matches!(name, "bash" | "get_task_output" | "kill_task")
            || self.inherited_task_specs.iter().all(|spec| {
                self.scope.allows(&spec.name)
                    && self.tools.get(&spec.name).is_some_and(|registered| {
                        registered.origin == ToolOrigin::Builtin
                            && registered.tool.definition() == *spec
                    })
            })
    }

    pub fn get(&self, name: &str) -> Option<RegisteredTool> {
        if !self.scope.allows(name) || !self.matches_inherited_tasks(name) {
            return None;
        }
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.scope.allows(name) && self.tools.contains_key(name)
    }

    pub fn is_registered_anywhere(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn is_declared_anywhere(&self, name: &str) -> bool {
        self.inherited_declared_names
            .as_ref()
            .is_some_and(|declared| declared.contains(name))
    }

    pub fn registered_or_declared_names(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = self.tools.keys().cloned().collect();
        if let Some(declared) = &self.inherited_declared_names {
            names.extend(declared.iter().cloned());
        }
        names
    }

    pub fn resolve_allowed(&self, name: &str) -> Result<RegisteredTool, ToolLookupError> {
        let is_registered = self.tools.contains_key(name);
        let is_declared = self.is_declared_anywhere(name);
        if !self.scope.allows(name) {
            if self.inherited_declared_names.is_some() && (is_registered || is_declared) {
                return Err(ToolLookupError::Disallowed {
                    name: name.to_string(),
                });
            }
            return Err(ToolLookupError::Unknown {
                name: name.to_string(),
            });
        }
        if !self.matches_inherited_tasks(name) {
            return Err(ToolLookupError::Disallowed { name: name.into() });
        }
        match self.tools.get(name) {
            Some(registered) => Ok(registered.clone()),
            None if is_declared => Err(ToolLookupError::Unavailable {
                name: name.to_string(),
            }),
            None => Err(ToolLookupError::Unknown {
                name: name.to_string(),
            }),
        }
    }

    /// Suggest only tools declared for direct use. A fork inherits its parent's
    /// declarations, which can differ from a freshly planned tool surface.
    pub fn format_lookup_error(&self, error: &ToolLookupError) -> String {
        use crate::name_match::{whole_name_match, NameMatch, MAX_NAME_BYTES};

        let mut message = error.to_string();
        let ToolLookupError::Unknown { name } = error else {
            return message;
        };
        let visible: Vec<&str> = match self.inherited_declared_names() {
            Some(names) => names
                .iter()
                .map(String::as_str)
                .filter(|n| self.contains(n))
                .collect(),
            None => self
                .plan_surface()
                .active_specs
                .iter()
                .map(|spec| spec.name.as_str())
                .collect(),
        };
        if !name.is_empty() && name.len() <= MAX_NAME_BYTES {
            let query = name.to_ascii_lowercase();
            let mut matches: Vec<_> = visible
                .iter()
                .copied()
                .filter(|candidate| candidate.len() <= MAX_NAME_BYTES)
                .filter_map(|candidate| {
                    let score = whole_name_match(&query, &candidate.to_ascii_lowercase());
                    (score.0 != NameMatch::Distant).then_some((score, candidate))
                })
                .collect();
            matches.sort_unstable();
            let suggestions: Vec<_> = matches.into_iter().take(3).map(|(_, name)| name).collect();
            if !suggestions.is_empty() {
                message.push_str(&format!(". Did you mean: {}?", suggestions.join(", ")));
            }
        }
        if self.is_bridge_available() && visible.contains(&"tool_search") {
            if !message.ends_with('?') {
                message.push('.');
            }
            message.push_str(" Other tools can be discovered with tool_search.");
        }
        message
    }

    pub(crate) fn has_registered(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn scope(&self) -> &ToolScope {
        &self.scope
    }

    pub(crate) fn with_scope(&self, scope: ToolScope) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope,
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args: serde_json::Value,
    ) -> ToolRunResult {
        let registered = match self.resolve_allowed(name) {
            Ok(registered) => registered,
            Err(err) => {
                let message = self.format_lookup_error(&err);
                return ToolRunResult::new(false, message.clone(), message);
            }
        };
        let tool = Arc::clone(&registered.tool);
        tool.call(ctx, args).await
    }

    pub(crate) fn insert_host(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if matches!(registered.origin, ToolOrigin::Mcp { .. }) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        if self.tools.contains_key(&name) {
            return Err(RegistrationError::DuplicateName { name });
        }
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn replace_host(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if matches!(registered.origin, ToolOrigin::Mcp { .. }) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn remove_host(&self, name: &str) -> Self {
        let mut tools = self.tools.clone();
        tools.remove(name);
        Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn replace_mcp(
        &self,
        generation: u64,
        tools: Vec<RegisteredTool>,
    ) -> Result<Self, RegistrationError> {
        if generation <= self.generation {
            return Err(RegistrationError::StaleGeneration {
                current: self.generation,
                attempted: generation,
            });
        }

        let mut preserved = BTreeMap::new();
        for (name, registered) in &self.tools {
            if !matches!(registered.origin, ToolOrigin::Mcp { .. }) {
                preserved.insert(name.clone(), registered.clone());
            }
        }

        let mut incoming = BTreeMap::new();
        for registered in tools {
            let name = registered.tool.id().to_string();
            if incoming.contains_key(&name) || preserved.contains_key(&name) {
                return Err(RegistrationError::DuplicateName { name });
            }
            if !matches!(registered.origin, ToolOrigin::Mcp { .. }) {
                return Err(RegistrationError::InvalidOrigin { name });
            }
            validate_registered(&registered)?;
            incoming.insert(name, registered);
        }

        preserved.append(&mut incoming);
        Ok(Self {
            generation,
            tools: preserved,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn replace_skill_loader(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if !matches!(registered.origin, ToolOrigin::SkillLoader) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn clear_skill_loader(&self) -> Self {
        let mut tools = self.tools.clone();
        if tools
            .get("load_skill")
            .is_some_and(|registered| matches!(registered.origin, ToolOrigin::SkillLoader))
        {
            tools.remove("load_skill");
        }
        Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }
}

fn is_name_segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_host_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && !name.contains("__")
        && is_name_segment(name)
}

fn split_qualified_name(name: &str) -> Option<(&str, &str)> {
    if name.len() > MAX_TOOL_NAME_LEN {
        return None;
    }
    let (server, tool) = name.split_once("__")?;
    if !is_name_segment(server) || !is_name_segment(tool) || tool.contains("__") {
        return None;
    }
    Some((server, tool))
}

/// Validates `<server>__<tool>` naming constraints (non-empty segments, `[A-Za-z0-9_-]`, max 64 bytes).
pub fn is_valid_mcp_qualified_tool_name(name: &str) -> bool {
    split_qualified_name(name).is_some()
}

fn validate_registered(registered: &RegisteredTool) -> Result<String, RegistrationError> {
    let name = registered.tool.id().to_string();
    if registered.tool.definition().name != name {
        return Err(RegistrationError::InvalidName { name });
    }
    match (&registered.origin, &registered.access) {
        (ToolOrigin::Builtin, RegistrationAccess::Builtin) => {
            if !is_host_tool_name(&name) {
                return Err(RegistrationError::InvalidName { name });
            }
            Ok(name)
        }
        (ToolOrigin::SkillLoader, RegistrationAccess::Skill { .. }) => {
            if !is_host_tool_name(&name) {
                return Err(RegistrationError::InvalidName { name });
            }
            Ok(name)
        }
        (ToolOrigin::Mcp { server, tool, .. }, RegistrationAccess::Mcp) => {
            let Some((name_server, name_tool)) = split_qualified_name(&name) else {
                return Err(RegistrationError::InvalidName { name });
            };
            if name_server != server.as_str() || name_tool != tool.as_str() {
                return Err(RegistrationError::InvalidOrigin { name });
            }
            Ok(name)
        }
        _ => Err(RegistrationError::InvalidOrigin { name }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bg_contract_fork_full_bash_digests_stay_with_the_backend() {
        use crate::{BackendShell, BackgroundTaskPolicy, FinishPolicy, ToolBridge};

        struct Backend(BackendShell);
        #[async_trait::async_trait]
        impl crate::CommandBackend for Backend {
            fn shell_capability(&self) -> BackendShell {
                self.0.clone()
            }

            async fn spawn(
                &self,
                _: crate::CommandSpec,
                _: tokio_util::sync::CancellationToken,
            ) -> crate::BackendResult<Arc<dyn crate::CommandHandle>> {
                panic!("reading a tool declaration must not launch a command");
            }
        }

        let shells = [
            BackendShell::Bash {
                program: "/bin/bash".into(),
            },
            BackendShell::PosixSh {
                program: "/bin/sh".into(),
            },
            BackendShell::Unknown,
        ];
        assert_eq!(shells.len(), BASH_DECLARATIONS.len());
        for (index, shell) in shells.into_iter().enumerate() {
            let mut bridge =
                ToolBridge::mvp_with(None, Arc::new(Backend(shell)), crate::FileOpLock::new());
            for (auto_wake, finish_policy) in [
                (true, FinishPolicy::InteractiveRoot),
                (false, FinishPolicy::InteractiveRoot),
                (false, FinishPolicy::HeadlessBlock),
                (false, FinishPolicy::ChildBlock),
            ] {
                bridge = bridge.with_background_policy(BackgroundTaskPolicy {
                    can_background_bash: true,
                    auto_wake,
                    finish_policy,
                });
                let spec = bridge.snapshot().get("bash").unwrap().tool.definition();
                let current = bash_digest(&spec);
                let mut previous = spec.clone();
                previous.parameters["properties"]["timeout"]["description"] =
                    "Total timeout in ms. Omit or pass 0 for the host limit.".into();
                assert!(matches_legacy_bash(&previous));
                assert!(ToolSnapshot::compatible_bash_declarations(
                    &bash_digest(&previous),
                    &current
                ));
                previous.parameters["properties"]["timeout"]["description"] = "changed".into();
                assert!(!ToolSnapshot::compatible_bash_declarations(
                    &bash_digest(&previous),
                    &current
                ));
                assert!(
                    ToolSnapshot::current_bash_declaration(&current),
                    "{current}"
                );
                assert!(!matches_legacy_bash(&spec));
                for (other, family) in BASH_DECLARATIONS.iter().enumerate() {
                    for prior in family.prior.iter().chain(family.current) {
                        assert_eq!(
                            ToolSnapshot::compatible_bash_declarations(prior, &current),
                            index == other,
                            "{prior} -> {current}"
                        );
                    }
                }
            }
        }
    }

    struct Stub(&'static str);

    #[async_trait::async_trait]
    impl ErasedTool for Stub {
        fn id(&self) -> &str {
            self.0
        }

        fn definition(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.to_string(),
                description: "stub".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn call(&self, _: ToolContext, args: serde_json::Value) -> ToolRunResult {
            ToolRunResult::new(true, args.to_string(), "stub")
        }
    }

    fn host(name: &'static str, origin: ToolOrigin) -> RegisteredTool {
        let access = match origin {
            ToolOrigin::SkillLoader => RegistrationAccess::Skill {
                catalog: Arc::new(SkillCatalog::default()),
            },
            _ => RegistrationAccess::Builtin,
        };
        RegisteredTool {
            tool: Arc::new(Stub(name)),
            origin,
            access,
        }
    }

    fn mcp(qualified: &'static str, server: &str, tool: &str) -> RegisteredTool {
        RegisteredTool {
            tool: Arc::new(Stub(qualified)),
            origin: ToolOrigin::Mcp {
                server: server.to_string(),
                tool: tool.to_string(),
                config_fingerprint: "fp".into(),
            },
            access: RegistrationAccess::Mcp,
        }
    }

    #[test]
    fn replace_mcp_keeps_builtin_and_skill_loader() {
        let snap = ToolSnapshot::default()
            .insert_host(host("read_file", ToolOrigin::Builtin))
            .unwrap()
            .insert_host(host("load_skill", ToolOrigin::SkillLoader))
            .unwrap();
        let next = snap
            .replace_mcp(1, vec![mcp("a__echo", "a", "echo")])
            .unwrap();
        assert!(next.get("read_file").is_some());
        assert!(next.get("load_skill").is_some());
        assert!(next.get("a__echo").is_some());

        let cleared = next.replace_mcp(2, vec![]).unwrap();
        assert!(cleared.get("read_file").is_some());
        assert!(cleared.get("load_skill").is_some());
        assert!(cleared.get("a__echo").is_none());
        assert_eq!(cleared.generation, 2);
    }

    #[test]
    fn clear_skill_loader_removes_only_the_loader() {
        let snap = ToolSnapshot::default()
            .insert_host(host("read_file", ToolOrigin::Builtin))
            .unwrap()
            .insert_host(host("load_skill", ToolOrigin::SkillLoader))
            .unwrap();
        let cleared = snap.clear_skill_loader();
        assert!(cleared.get("read_file").is_some());
        assert!(cleared.get("load_skill").is_none());
        assert_eq!(cleared.generation, snap.generation);
    }

    #[test]
    fn origin_must_match_qualified_name() {
        let err = ToolSnapshot::default()
            .replace_mcp(1, vec![mcp("a__echo", "b", "echo")])
            .unwrap_err();
        assert_eq!(
            err,
            RegistrationError::InvalidOrigin {
                name: "a__echo".into(),
            }
        );
    }

    #[test]
    fn invalid_qualified_name_is_rejected() {
        let err = ToolSnapshot::default()
            .replace_mcp(1, vec![mcp("not-qualified", "not-qualified", "x")])
            .unwrap_err();
        assert_eq!(
            err,
            RegistrationError::InvalidName {
                name: "not-qualified".into(),
            }
        );
    }
}
