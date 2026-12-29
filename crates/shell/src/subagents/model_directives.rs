//! Parse only direct user instructions. Never scan a conversation for model names.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::LazyLock;

use protocol::{ModelTokenError, UserItem};
use regex::Regex;

use super::model::{
    qualified_model, resolve_route_preferring_provider, route_token, ModelProhibitions,
};
use crate::RouteSnapshot;

pub(super) type Choice = Result<String, String>;

/// The empty key addresses generic subagents. A single choice applies to the
/// role throughout the turn. Multiple choices are consumed in tool-call order.
#[derive(Default)]
pub(crate) struct ModelDirectives {
    by_role: BTreeMap<String, Requests>,
    // A negative instruction must also survive role defaults and route fallback.
    pub(crate) prohibited: ModelProhibitions,
}

enum Requests {
    All(Choice),
    Ordered(VecDeque<Choice>),
    // A role-specific cancellation masks a generic instruction for this turn.
    RoleDefault,
}

impl Requests {
    fn append(&mut self, choice: Choice) {
        match self {
            Self::RoleDefault => *self = Self::All(choice),
            Self::All(first) => *self = Self::Ordered(VecDeque::from([first.clone(), choice])),
            Self::Ordered(queue) => queue.push_back(choice),
        }
    }

    fn revoke(&mut self, model: &str) {
        match self {
            Self::All(Ok(selected)) if selected == model => *self = Self::RoleDefault,
            Self::Ordered(queue) => queue.retain(|c| c.as_deref() != Ok(model)),
            _ => {}
        }
    }
}

pub(crate) struct TakenOrderedDirective {
    key: String,
    choice: Choice,
}

impl ModelDirectives {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn take_for_role(&mut self, role: &str) -> Option<Choice> {
        self.take_for_role_tracked(role).0
    }

    pub(crate) fn take_for_role_tracked(
        &mut self,
        role: &str,
    ) -> (Option<Choice>, Option<TakenOrderedDirective>) {
        let key = if self.by_role.contains_key(role) {
            role
        } else {
            ""
        };
        match self.by_role.get_mut(key) {
            Some(Requests::All(choice)) => (Some(choice.clone()), None),
            Some(Requests::Ordered(choices)) => match choices.pop_front() {
                Some(choice) => (
                    Some(choice.clone()),
                    Some(TakenOrderedDirective {
                        key: key.to_owned(),
                        choice,
                    }),
                ),
                None => (None, None),
            },
            Some(Requests::RoleDefault) | None => (None, None),
        }
    }

    pub(crate) fn restore_ordered(&mut self, taken: TakenOrderedDirective) {
        if let Some(Requests::Ordered(choices)) = self.by_role.get_mut(&taken.key) {
            choices.push_front(taken.choice);
        }
    }

    pub(crate) fn apply_turn_user(&mut self, user: &UserItem, ctx: &crate::TurnCtx) {
        self.apply_user(
            user,
            &ctx.routes,
            Some((&ctx.route_name, &ctx.sampler.model())),
        );
    }

    pub(crate) fn apply_user(
        &mut self,
        user: &UserItem,
        routes: &[RouteSnapshot],
        active: Option<(&str, &str)>,
    ) {
        if let Some(text) = crate::aux_model::extract_user_text_source_with_store(user, None) {
            self.apply_text(&text, routes, active);
        }
    }

    fn prohibit(&mut self, target: &str, model: &str) {
        self.prohibited.insert(target, model);
        if target.is_empty() {
            for requests in self.by_role.values_mut() {
                requests.revoke(model);
            }
        } else if let Some(requests) = self.by_role.get_mut(target) {
            requests.revoke(model);
        } else if matches!(self.by_role.get(""), Some(Requests::All(Ok(generic))) if generic == model)
        {
            self.by_role
                .insert(target.to_owned(), Requests::RoleDefault);
        }
    }

    fn prohibit_model(
        &mut self,
        role: &str,
        token: &str,
        routes: &[RouteSnapshot],
        active: Option<(&str, &str)>,
    ) {
        // The picker may have removed the active model. Do not add it back
        // to the catalog used for positive selections.
        if let Some((provider, id)) = active {
            let live = qualified_model(provider, id);
            let qualified = token
                .split_once('/')
                .is_some_and(|(prefix, _)| routes.iter().any(|route| route.route_name == prefix));
            if token == live || (!qualified && token == id) {
                self.prohibit(role, &live);
                return;
            }
        }
        match resolve_route_preferring_provider(routes, active.map(|r| r.0), token) {
            Ok(route) => self.prohibit(role, &route_token(route)),
            Err(ModelTokenError::Ambiguous { token, .. }) => {
                // The parent provider did not disambiguate the bare ID. None
                // of its candidates may become the default or a follow-up.
                for route in routes.iter().filter(|r| r.model_id == token) {
                    self.prohibit(role, &route_token(route));
                }
            }
            Err(ModelTokenError::Unknown { .. }) => {
                // A previous child can outlive its provider's catalog entry.
                if let Some((provider, model)) = token.split_once('/') {
                    if !provider.is_empty() && !model.is_empty() {
                        self.prohibit(role, token);
                    }
                }
            }
        }
    }

    fn apply_text(&mut self, text: &str, routes: &[RouteSnapshot], active: Option<(&str, &str)>) {
        // The first choice for each role replaces a previous message's choices.
        let mut assigned = BTreeSet::new();
        for line in instruction_lines(text) {
            let line = INLINE_CODE.replace_all(line, protect_inline_code);
            for mut sentence in SENTENCE_SPLIT.split(&line).map(str::trim) {
                // Consume only the reset. Later clauses can still select or ban models.
                while let Some(reset) = RESET.find(sentence) {
                    assigned.clear();
                    self.by_role.clear();
                    sentence = sentence[reset.end()..].trim_start();
                }
                if let Some(instruction) = direct_instruction(sentence) {
                    let joined = SPAWN_BEFORE_COMMA.replace(instruction, "子代理");
                    for command in model_commands(&joined) {
                        self.apply_command(command, routes, active, &mut assigned);
                    }
                }
            }
        }
    }

    fn apply_command(
        &mut self,
        command: ModelCommand<'_>,
        routes: &[RouteSnapshot],
        active: Option<(&str, &str)>,
        assigned: &mut BTreeSet<String>,
    ) {
        let ModelCommand {
            target,
            models,
            explicit_model,
            prohibited,
        } = command;
        let mut tokens = model_tokens(models);
        if prohibited {
            for token in tokens.filter(|t| explicit_model || !is_grade_or_tool_word(t)) {
                self.prohibit_model(&target, token, routes, active);
            }
            return;
        }
        // Alternatives are not ordered positive selections.
        let Some(token) = tokens.next() else { return };
        if tokens.next().is_some() || (!explicit_model && is_grade_or_tool_word(token)) {
            return;
        }
        let choice = match resolve_route_preferring_provider(routes, active.map(|r| r.0), token) {
            Ok(route) => {
                let model = route_token(route);
                self.prohibited.remove(&target, &model);
                Ok(model)
            }
            Err(ModelTokenError::Unknown { .. }) => {
                if is_grade_keyword(token) || (!explicit_model && !looks_like_model_token(token, routes)) {
                    return;
                }
                Err("The user-requested subagent model is unavailable. Check the model name.".to_owned())
            }
            Err(ModelTokenError::Ambiguous { token, choices }) => Err(format!(
                "The requested model '{token}' is ambiguous. Specify provider/model (candidates: {}).",
                choices.join(", ")
            )),
        };
        if assigned.insert(target.clone()) {
            self.by_role.insert(target, Requests::All(choice));
        } else if let Some(requests) = self.by_role.get_mut(&target) {
            requests.append(choice);
        }
    }
}

fn model_tokens(models: &str) -> impl Iterator<Item = &str> {
    MODEL_SEPARATOR
        .split(models)
        .map(|s| s.trim_matches(['`', '"', '\'']))
}

// Keep individual quoted role/model tokens, but hide delimiters inside code
// before splitting sentences and clauses.
fn protect_inline_code(span: &regex::Captures<'_>) -> String {
    if span[1].contains(char::is_whitespace) || span[1].contains([',', '，', '、', '。', ';', '；'])
    {
        "<code>".to_owned()
    } else {
        span[0].to_owned()
    }
}

/// Exclude examples before looking for sentences, including fences opened in
/// list items. A shorter marker or a code line with trailing text cannot close one.
fn instruction_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut fence: Option<(char, usize)> = None;
    let mut example = false;
    text.lines().map(str::trim).filter_map(move |line| {
        if let Some((marker, width)) = fence {
            if line.len() >= width && line.trim_start_matches(marker).is_empty() {
                fence = None;
                example = false;
            }
            return None;
        }
        if line.is_empty() {
            example = false;
            return None;
        }
        let line = LIST_MARKER.find(line).map_or(line, |m| &line[m.end()..]);
        if line.starts_with('>') {
            return None;
        }
        if let Some(marker @ ('`' | '~')) = line.chars().next() {
            let width = line.len() - line.trim_start_matches(marker).len();
            if width >= 3 {
                fence = Some((marker, width));
                return None;
            }
        }
        if line.ends_with([':', '：']) {
            let heading = PATH_TOKEN.replace_all(line, " ");
            example |= EXAMPLE_HEADING.is_match(&heading) || EXAMPLE_INLINE.is_match(&heading);
        }
        example |= EXAMPLE_BLOCK.is_match(line);
        (!example).then_some(line)
    })
}

// A condition or description of past work may govern several clauses. Test
// only prose for these markers, keeping the original text for route resolution.
fn direct_instruction(sentence: &str) -> Option<&str> {
    let sentence = if NEGATIVE_PREFIX.is_match(sentence) {
        // "Never use X, even if ..." is an unconditional prohibition.
        EVEN_IF
            .find(sentence)
            .map_or(sentence, |m| &sentence[..m.start()])
    } else {
        sentence
    };
    let prose = PATH_TOKEN.replace_all(sentence, " ");
    (!sentence.is_empty() && !CONDITIONAL.is_match(&prose) && !EXAMPLE_INLINE.is_match(&prose))
        .then_some(sentence)
}

struct ModelCommand<'a> {
    target: String,
    models: &'a str,
    explicit_model: bool,
    prohibited: bool,
}

/// Resolve the scope of negation before any positive selection can lift a ban.
fn model_commands(sentence: &str) -> impl Iterator<Item = ModelCommand<'_>> {
    let mut clauses = sentence.split([',', '，']).map(str::trim).peekable();
    let mut list_target: Option<String> = None;
    std::iter::from_fn(move || {
        let clause = clauses
            .next()?
            .trim_end_matches(['.', '!', '！'])
            .trim_end();
        let trailing_ban = clauses
            .next_if(|next| NEGATIVE_AFTER_COMMA.is_match(next))
            .is_some();
        let suffix = NEGATIVE_SUFFIX.find(clause);
        let clause = suffix.map_or(clause, |m| &clause[..m.start()]);
        Some((clause, trailing_ban || suffix.is_some()))
    })
    .flat_map(|(clause, banned)| clause.split('、').map(move |part| (part.trim(), banned)))
    .filter_map(move |(part, banned)| {
        let prefix = NEGATIVE_PREFIX.find(part);
        let command = prefix.map_or(part, |m| {
            let tail = &part[m.end()..];
            NEGATIVE_WORK
                .find(tail)
                .map_or(tail, |work| &tail[..work.start()])
        });
        let previous = list_target.take();
        let parsed = directive(command.trim(), banned || prefix.is_some()).or_else(|| {
            // Only a bare list can extend a prohibition. A new role command
            // or unrelated prose ends it, even when it contains "and" or "or".
            let target = previous?;
            let models = LIST_CONJUNCTION
                .find(part)
                .map_or(part, |m| &part[m.end()..]);
            BARE_MODELS.is_match(models).then_some(ModelCommand {
                target,
                models,
                explicit_model: false,
                prohibited: true,
            })
        })?;
        if parsed.prohibited
            && (parsed.explicit_model
                || model_tokens(parsed.models).any(|t| !is_grade_or_tool_word(t)))
        {
            list_target = Some(parsed.target.clone());
        }
        Some(parsed)
    })
}

static LIST_MARKER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-*+]|[0-9]{1,9}[.)])\s+").expect("valid list marker"));

static INLINE_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x60([^\x60]*)\x60").expect("valid inline code"));

static PATH_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:[A-Za-z0-9_@:+-]*[./\\])+[A-Za-z0-9_@:+-]+").expect("valid path token")
});

static EVEN_IF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[,，]\s*even\s+if\b").expect("valid exception clause"));

static LIST_CONJUNCTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:and|or)\s+").expect("valid list conjunction"));

static EXAMPLE_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(?:examples?|translations?|quotes?)|示例|引用|原文)\s*[:：]$")
        .expect("valid example heading")
});

static SENTENCE_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[。；;]|[.!]\s+").expect("valid sentence splitter"));

static EXAMPLE_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    // Match an introduction, not a word inside a path such as src/quote.rs.
    Regex::new(
        r"(?ix)^ (?:
            (?:请)?(?:(?:以下是|下面是|这是)(?:一个|一段)?)?(?:示例|引用|原文|翻译(?:成|为|以下|下面|这|该)) |
            (?:请)?(?:把|将)[^。；;]*翻译(?:成|为) |
            (?:here\s+is|here's|this\s+is)\s+(?:an?\s+)?(?:example|translation|quote)\b |
            (?:(?:can|could|would)\s+you\s+)?(?:please\s+)?(?:for\s+example|example|translate|translation|quoted?)(?:\s|[:,：]|$)
        )
    ",
    )
    .expect("valid example block markers")
});

static EXAMPLE_INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        举例|例如|比如|上次|上回|上一轮|上一次|之前|过去|曾经|原先|以往|
        \b(?:previously|earlier|last\s+(?:time|turn)|in\s+the\s+past)\b
    ",
    )
    .expect("valid example inline markers")
});

static CONDITIONAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        如果|假如|假设|除非|只有|否则|会怎样|怎么样|
        \b(?:if|unless|when)\b
    ",
    )
    .expect("valid conditional markers")
});

static NEGATIVE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)^(?:请|please\s+)?(?:不要|别|禁止|不得|不允许|不准|不能|(?:do\s+not|don['’]t|never)\s+)\s*")
        .expect("valid negative prefix")
});

static NEGATIVE_WORK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+to\s+(?:check|read|inspect|review|analyze|test|write|edit)\b")
        .expect("valid negative work suffix")
});

const BAN_ZH: &str = r"(?:是被禁止的|是禁止的|被禁止|是不允许的)";
const BAN_EN: &str = r"is\s+(?:[a-z]+ly\s+)*(?:forbidden|prohibited|not\s+(?:allowed|permitted))\b";

static NEGATIVE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(?:{BAN_ZH}$|\s+{BAN_EN})")).expect("valid negative suffix")
});

static NEGATIVE_AFTER_COMMA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^(?:(?:这|这种做法|这样做)?{BAN_ZH}|(?:which|this|that|it)\s+{BAN_EN})"
    ))
    .expect("valid trailing prohibition")
});

static RESET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        ^(?:(?:不|算了)[，,]\s*)?请?
        (?: 取消(?:这个|之前的|刚才的)?(?:模型)?指定|撤销(?:模型)?指定
          | (?:改用|用|按|保持|恢复)默认(?:设置|配置|模型)?
          | (?:cancel|revoke)\s+(?:that|the\s+(?:model\s+)?(?:choice|override))
          | use\s+(?:the\s+)?default\s+model
        )(?:[，,]|[.!！\s]*$)
    "#,
    )
    .expect("valid reset")
});

static SPAWN_BEFORE_COMMA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:请)?派(?:一个)?子代理[，,]\s*").expect("valid spawn prefix"));

fn is_grade_keyword(token: &str) -> bool {
    token.eq_ignore_ascii_case("small")
        || token.eq_ignore_ascii_case("default")
        || token.eq_ignore_ascii_case("inherit")
}

fn is_grade_or_tool_word(token: &str) -> bool {
    if is_grade_keyword(token) {
        return true;
    }
    matches!(
        token.to_ascii_lowercase().as_str(),
        "read_file"
            | "write_file"
            | "edit_file"
            | "list_dir"
            | "grep"
            | "bash"
            | "git"
            | "cargo"
            | "tool_search"
            | "tool_call"
            | "spawn_agent"
            | "wait_agent"
            | "send_agent_message"
            | "interrupt_agent"
            | "list_agents"
            | "ask_user"
            | "todo_write"
            | "load_skill"
            | "get_task_output"
            | "kill_task"
    )
}

fn looks_like_model_token(token: &str, routes: &[RouteSnapshot]) -> bool {
    if is_grade_or_tool_word(token) {
        return false;
    }
    if let Some((prefix, rest)) = token.split_once('/') {
        return !prefix.is_empty()
            && !rest.is_empty()
            && (routes.iter().any(|r| r.route_name == prefix) || rest.contains(':'));
    }
    false
}

const MODEL: &str = r#"[\x60"']?[a-z0-9_][a-z0-9_./:@+-]*[\x60"']?"#;
const SEPARATOR: &str = r"(?:\s*或者?\s*|\s+(?:or|and)\s+)";
static MODEL_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i){SEPARATOR}")).expect("valid model separator"));
static BARE_MODELS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("(?i)^{MODEL}(?:{SEPARATOR}{MODEL})*$")).expect("valid bare models")
});

fn directive(clause: &str, prohibited: bool) -> Option<ModelCommand<'_>> {
    // Both ends are anchored. Descriptions of an action, code samples, quoted
    // instructions and conditional suffixes must not authorize a route change.
    static COMMANDS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        const ROLE: &str = r"(?:(?:所有|全部|任何)?(?:子代理|子智能体)|(?:(?:any|all|every)\s+)?sub-?agents?|[a-z0-9_-]{1,64})";
        let target = format!(r"(?P<target>\x60{ROLE}\x60|{ROLE})");
        let models = format!(r"(?P<models>{MODEL}(?:{SEPARATOR}{MODEL})*)");
        const WORK: &str = r"(?:
            \s*(?:来|做|执行|进行|再|负责)?(?:独立|并行|代码|项目|深入)*
            (?:研究|调查|审查|审阅|审核|调研|检查|运行|核对|分析|测试|实现|修改|开发|排查|复核)
            (?:一次|代码|是否有问题[？?]?|这个问题|当前改动)?
        )?";
        [
            format!(r"(?ix)^(?:请|please\s+)?\s*
                (?:让|给|派|指定|(?:have|let|spawn|run|start|set)\s+)?\s*
                (?:the\s+|an?\s+|一个)?\s*{target}\s*(?:子代理|sub-?agent)?\s*[，,]?\s*
                (?:使用|用|采用|(?P<kw1>模型)\s*(?:为|设为|[:=：])|(?:(?:to|should|must)\s+)?use\s+|using\s+|with\s+|on\s+|(?P<kw2>model)\s*[:=])
                \s*(?:(?P<kw3>模型|model)(?:\s*[:=]|\s+))?\s*{models}{WORK}$"),
            format!(r"(?ix)^(?:请|please\s+)?\s*(?:使用|用|use\s+|(?P<gerund>using)\s+)\s*(?:(?P<kw1>模型|model)\s+)?\s*
                {models}\s*(?:(?P<kw2>模型)\s*)?(?:作为|当|给|启动|派|跑|的|for\s+|as\s+)\s*
                (?:the\s+|an?\s+|一个)?\s*{target}{WORK}$"),
        ].map(|s| Regex::new(&s).expect("valid subagent model command"))
    });
    let clause = clause.trim_end_matches(['.', '!', '！']).trim();
    let captures = COMMANDS.iter().find_map(|re| re.captures(clause))?;
    if !prohibited && captures.name("gerund").is_some() {
        return None;
    }
    let explicit_model = captures.name("kw1").is_some()
        || captures.name("kw2").is_some()
        || captures.name("kw3").is_some();
    let target = captures["target"].trim_matches('`').to_ascii_lowercase();
    let key = match target.split_whitespace().last()? {
        "subagent" | "sub-agent" | "subagents" | "sub-agents" => String::new(),
        role if role.ends_with("子代理") || role.ends_with("子智能体") => String::new(),
        _ => target,
    };
    Some(ModelCommand {
        target: key,
        models: captures.name("models")?.as_str(),
        explicit_model,
        prohibited,
    })
}
