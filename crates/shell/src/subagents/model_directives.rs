//! Parse only direct user instructions. Never scan a conversation for model names.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::LazyLock;

use protocol::{ModelTokenError, UserItem};
use regex::Regex;

use super::model::{resolve_route_preferring_provider, route_token};
use crate::RouteSnapshot;

pub(super) type Choice = Result<String, String>;

/// The empty key addresses generic subagents. A single choice applies to the
/// role throughout the turn. Multiple choices are consumed in tool-call order.
#[derive(Default)]
pub(crate) struct ModelDirectives {
    by_role: BTreeMap<String, Requests>,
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

    pub(crate) fn apply_user(
        &mut self,
        user: &UserItem,
        routes: &[RouteSnapshot],
        parent_provider: Option<&str>,
    ) {
        if let Some(text) = crate::aux_model::extract_user_text_source_with_store(user, None) {
            self.apply_text(&text, routes, parent_provider);
        }
    }

    fn revoke(&mut self, target: String, model: &str) {
        if target.is_empty() {
            for requests in self.by_role.values_mut() {
                requests.revoke(model);
            }
        } else if let Some(requests) = self.by_role.get_mut(&target) {
            requests.revoke(model);
        } else if matches!(self.by_role.get(""), Some(Requests::All(Ok(generic))) if generic == model)
        {
            self.by_role.insert(target, Requests::RoleDefault);
        }
    }

    fn apply_text(&mut self, text: &str, routes: &[RouteSnapshot], parent_provider: Option<&str>) {
        // The first choice for each role replaces a previous message's choices.
        let mut assigned = BTreeSet::new();
        let mut fence = None;
        let mut example = false;
        for line in text.lines().map(str::trim) {
            if let Some(marker) = fence {
                if line.starts_with(marker) {
                    fence = None;
                }
                continue;
            }
            if let Some(marker) = ["~~~", "```"]
                .into_iter()
                .find(|prefix| line.starts_with(prefix))
            {
                fence = Some(marker);
                continue;
            }
            if line.starts_with('>') {
                continue;
            }
            if line.is_empty() {
                example = false;
                continue;
            }
            let trimmed_end = line.trim_end();
            // An unquoted example can span lines. Discard it as a unit.
            if EXAMPLE_BLOCK.is_match(line)
                || ((trimmed_end.ends_with(':') || trimmed_end.ends_with('：'))
                    && EXAMPLE_INLINE.is_match(line))
            {
                example = true;
            }
            if example {
                continue;
            }
            for sentence in SENTENCE_SPLIT.split(line).map(str::trim) {
                if RESET.is_match(sentence) {
                    assigned.clear();
                    self.by_role.clear();
                    continue;
                }
                // A condition or a description of past work can govern every
                // clause. A separate prohibition on edits or tools cannot.
                if CONDITIONAL.is_match(sentence) || EXAMPLE_INLINE.is_match(sentence) {
                    continue;
                }
                // A comma following "派一个子代理" is part of the instruction.
                let joined = SPAWN_BEFORE_COMMA.replace(sentence, "子代理");
                for clause in joined.split([',', '，', '、']).map(str::trim) {
                    let negative = NEGATIVE_PREFIX.find(clause);
                    let command = negative.map_or(clause, |prefix| &clause[prefix.end()..]);
                    let Some((target, token, explicit_model)) = directive(command) else {
                        continue;
                    };
                    if !explicit_model && is_grade_or_tool_word(token) {
                        continue;
                    }
                    if negative.is_some() {
                        if let Ok(route) =
                            resolve_route_preferring_provider(routes, parent_provider, token)
                        {
                            self.revoke(target, &route_token(route));
                        }
                        continue;
                    }
                    let choice = match resolve_route_preferring_provider(
                        routes,
                        parent_provider,
                        token,
                    ) {
                        Ok(route) => Ok(route_token(route)),
                        Err(ModelTokenError::Unknown { .. }) => {
                            if is_grade_keyword(token)
                                || (!explicit_model && !looks_like_model_token(token, routes))
                            {
                                continue;
                            }
                            Err("The user-requested subagent model is unavailable. Check the model name.".to_owned())
                        }
                        Err(ModelTokenError::Ambiguous { token: tok, choices }) => {
                            Err(format!(
                                "The requested model '{tok}' is ambiguous. Specify provider/model (candidates: {}).",
                                choices.join(", ")
                            ))
                        }
                    };
                    if assigned.insert(target.clone()) {
                        self.by_role.insert(target, Requests::All(choice));
                    } else if let Some(requests) = self.by_role.get_mut(&target) {
                        requests.append(choice);
                    }
                }
            }
        }
    }
}

static SENTENCE_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[。；;]|[.!]\s+").expect("valid sentence splitter"));

static EXAMPLE_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        示例|翻译(?:成|为|以下|下面|这|该)|引用|原文|
        \b(?:example|translate|translation|quoted?)\b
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
        如果|假如|假设|除非|只有|否则|会怎样|怎么样|是被禁止的|
        \b(?:if|unless|when|forbidden|prohibited)\b
    ",
    )
    .expect("valid conditional markers")
});

static NEGATIVE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)^(?:请|please\s+)?(?:不要|别|禁止|不得|不允许|不准|不能|(?:do\s+not|don't|never)\s+)\s*")
        .expect("valid negative prefix")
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

fn directive(clause: &str) -> Option<(String, &str, bool)> {
    // Both ends are anchored. Descriptions of an action, code samples, quoted
    // instructions and conditional suffixes must not authorize a route change.
    static COMMANDS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        const TARGET: &str = r"(?P<target>子代理|子智能体|sub-?agent|[a-z0-9_-]{1,64})";
        const MODEL: &str = r#"[\x60"']?(?P<model>[a-z0-9_][a-z0-9_./:@+-]*)[\x60"']?"#;
        const WORK: &str = r"(?:
            \s*(?:来|做|执行|进行|再|负责)?(?:独立|并行|代码|项目|深入)*
            (?:研究|调查|审查|审阅|审核|调研|检查|运行|核对|分析|测试|实现|修改|开发|排查|复核)
            (?:一次|代码|是否有问题[？?]?|这个问题|当前改动)?
        )?";
        [
            format!(r"(?ix)^(?:请|please\s+)?\s*
                (?:让|给|派|指定|(?:have|let|spawn|run|start|set)\s+)?\s*
                (?:the\s+|an?\s+|一个)?\s*{TARGET}\s*(?:子代理|sub-?agent)?\s*[，,]?\s*
                (?:使用|用|采用|(?P<kw1>模型)\s*(?:为|设为|[:=：])|(?:(?:to|should|must)\s+)?use\s+|using\s+|with\s+|on\s+|(?P<kw2>model)\s*[:=])
                \s*(?:(?P<kw3>模型|model)(?:\s*[:=]|\s+))?\s*{MODEL}{WORK}$"),
            format!(r"(?ix)^(?:请|please\s+)?\s*(?:使用|用|use\s+)\s*(?:(?P<kw1>模型|model)\s+)?\s*
                {MODEL}\s*(?:(?P<kw2>模型)\s*)?(?:作为|当|给|启动|派|跑|的|for\s+|as\s+)\s*
                (?:the\s+|an?\s+|一个)?\s*{TARGET}{WORK}$"),
        ].map(|s| Regex::new(&s).expect("valid subagent model command"))
    });
    let clause = clause.trim_end_matches(['.', '!', '！']).trim();
    let captures = COMMANDS.iter().find_map(|re| re.captures(clause))?;
    let explicit_model = captures.name("kw1").is_some()
        || captures.name("kw2").is_some()
        || captures.name("kw3").is_some();
    let target = captures["target"].to_ascii_lowercase();
    let key = match target.as_str() {
        "子代理" | "子智能体" | "subagent" | "sub-agent" => String::new(),
        _ => target,
    };
    Some((key, captures.name("model")?.as_str(), explicit_model))
}
