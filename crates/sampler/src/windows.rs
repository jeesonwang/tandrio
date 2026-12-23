use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use protocol::{ApiBackend, AuthScheme};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::client::{endpoint_url, same_origin};
use crate::headers::HeaderValues;
use crate::{EndpointUpdate, SamplerConfig, WindowCard};

pub(crate) const TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SourceId(pub(crate) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    Explicit,
    Runtime,
    Catalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowValue {
    pub tokens: u64,
    pub kind: WindowKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelWindows {
    pub context_window: u64,
    pub context_window_known: bool,
    pub max_completion_tokens: u32,
}

impl ModelWindows {
    pub fn known(self) -> Option<u64> {
        (self.context_window_known && self.context_window > 0).then_some(self.context_window)
    }

    pub fn new(w: Option<WindowValue>, max: u32) -> Self {
        Self {
            context_window: w.map_or(crate::DEFAULT_CONTEXT_WINDOW, |v| v.tokens),
            context_window_known: w.is_some(),
            max_completion_tokens: max,
        }
    }
}

#[derive(Default, Clone, Debug)]
struct Entry {
    catalog: Option<(u64, Instant)>,
    runtime: Option<(u64, Instant)>,
    lazy: bool,
    rechecked: bool,
    first_consumed: bool,
}

impl Entry {
    fn claim(&mut self, accepted: bool, regular_pending: bool, kind: Option<WindowKind>) -> bool {
        let needed = kind.is_none() || (self.lazy && kind == Some(WindowKind::Catalog));
        if !accepted || regular_pending || self.rechecked || !needed {
            return false;
        }
        self.rechecked = true;
        true
    }
}

fn apply_card(e: &mut Entry, c: WindowCard, fetched_at: Instant) {
    e.lazy |= c.lazy;
    if c.unloaded && e.runtime.is_none_or(|(_, at)| fetched_at >= at) {
        e.runtime = None;
    }
    if let Some(n) = c.catalog.filter(|&n| n > 0) {
        if e.catalog.is_none_or(|(_, at)| fetched_at >= at) {
            e.catalog = Some((n, fetched_at));
        }
    }
    if let Some(n) = c.runtime.filter(|&n| n > 0 && !c.unloaded) {
        if e.runtime.is_none_or(|(_, at)| fetched_at >= at) {
            e.runtime = Some((n, fetched_at));
        }
    }
}

fn select_entry(e: &Entry, now: Instant) -> Option<WindowValue> {
    [
        (e.runtime, WindowKind::Runtime),
        (e.catalog, WindowKind::Catalog),
    ]
    .into_iter()
    .find_map(|(slot, kind)| {
        let (tokens, at) = slot?;
        (now.saturating_duration_since(at) < TTL).then_some(WindowValue { tokens, kind })
    })
}

#[derive(Default, Clone, Debug)]
pub(crate) struct WindowBook(HashMap<SourceId, HashMap<String, Entry>>);

impl WindowBook {
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn merge(&mut self, s: SourceId, id: &str, c: WindowCard, now: Instant) {
        self.merge_at(s, id, c, now);
    }

    pub(crate) fn merge_at(&mut self, s: SourceId, id: &str, c: WindowCard, fetched_at: Instant) {
        let e = self
            .0
            .entry(s)
            .or_default()
            .entry(id.to_owned())
            .or_default();
        apply_card(e, c, fetched_at);
    }

    pub(crate) fn merge_seed(
        &mut self,
        s: SourceId,
        cards: &std::collections::BTreeMap<String, WindowCard>,
        observed_at: Instant,
    ) {
        for (id, card) in cards {
            self.merge_at(s, id, *card, observed_at);
        }
    }

    pub(crate) fn get(
        &self,
        s: SourceId,
        id: &str,
        explicit: Option<u64>,
        now: Instant,
    ) -> Option<WindowValue> {
        if let Some(tokens) = explicit {
            return (tokens > 0).then_some(WindowValue {
                tokens,
                kind: WindowKind::Explicit,
            });
        }
        let e = self.0.get(&s)?.get(id)?;
        select_entry(e, now)
    }

    pub(crate) fn preview(
        &self,
        s: Option<SourceId>,
        id: &str,
        explicit: Option<u64>,
        seed: Option<(&std::collections::BTreeMap<String, WindowCard>, Instant)>,
        now: Instant,
    ) -> Option<WindowValue> {
        if let Some(tokens) = explicit {
            return (tokens > 0).then_some(WindowValue {
                tokens,
                kind: WindowKind::Explicit,
            });
        }
        let mut entry = s
            .and_then(|src| self.0.get(&src))
            .and_then(|m| m.get(id))
            .cloned()
            .unwrap_or_default();
        if let Some((cards, observed_at)) = seed {
            if let Some(card) = cards.get(id) {
                apply_card(&mut entry, *card, observed_at);
            }
        }
        select_entry(&entry, now)
    }

    pub(crate) fn expiry_times(&self, s: SourceId, id: &str) -> (Option<Instant>, Option<Instant>) {
        let Some(e) = self.0.get(&s).and_then(|m| m.get(id)) else {
            return (None, None);
        };
        (
            e.catalog.and_then(|(_, at)| at.checked_add(TTL)),
            e.runtime.and_then(|(_, at)| at.checked_add(TTL)),
        )
    }

    pub(crate) fn has_expired_slot(&self, s: SourceId, id: &str, now: Instant) -> bool {
        let Some(e) = self.0.get(&s).and_then(|m| m.get(id)) else {
            return false;
        };
        [e.runtime, e.catalog]
            .into_iter()
            .flatten()
            .any(|(_, at)| now.saturating_duration_since(at) >= TTL)
    }

    pub(crate) fn first_consumed(&self, s: SourceId, id: &str) -> bool {
        self.0
            .get(&s)
            .and_then(|m| m.get(id))
            .is_some_and(|e| e.first_consumed)
    }

    pub(crate) fn consume_first(&mut self, s: SourceId, id: &str) {
        self.0
            .entry(s)
            .or_default()
            .entry(id.to_owned())
            .or_default()
            .first_consumed = true;
    }

    pub(crate) fn claim_recheck(
        &mut self,
        s: SourceId,
        id: &str,
        accepted: bool,
        regular_pending: bool,
        now: Instant,
    ) -> bool {
        let e = self
            .0
            .entry(s)
            .or_default()
            .entry(id.to_owned())
            .or_default();
        if e.first_consumed {
            return false;
        }
        let kind = select_entry(e, now).map(|v| v.kind);
        let claimed = e.claim(accepted, regular_pending, kind);
        if accepted && !regular_pending {
            e.first_consumed = true;
        }
        claimed
    }

    #[cfg(test)]
    pub(crate) fn recheck_state(&self, s: SourceId, id: &str) -> (bool, bool) {
        self.0
            .get(&s)
            .and_then(|m| m.get(id))
            .map_or((false, false), |e| (e.first_consumed, e.rechecked))
    }
}

#[derive(Default, Clone)]
pub(crate) struct Sources {
    next: u64,
    by_route: HashMap<String, HashMap<[u8; 32], SourceId>>,
}

impl std::fmt::Debug for Sources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sources")
            .field("next", &self.next)
            .field("routes", &self.by_route.len())
            .finish()
    }
}

impl Sources {
    pub(crate) fn lookup(&self, route: &str, fingerprint: [u8; 32]) -> Option<SourceId> {
        self.by_route.get(route)?.get(&fingerprint).copied()
    }

    pub(crate) fn intern(&mut self, route: &str, fingerprint: [u8; 32]) -> Option<SourceId> {
        let entries = self.by_route.entry(route.to_owned()).or_default();
        if let Some(id) = entries.get(&fingerprint) {
            return Some(*id);
        }
        self.next = self.next.checked_add(1)?;
        let id = SourceId(self.next);
        entries.insert(fingerprint, id);
        Some(id)
    }

    pub(crate) fn fresh(&mut self) -> Option<SourceId> {
        self.next = self.next.checked_add(1)?;
        Some(SourceId(self.next))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum AuthOrigin<'a> {
    Native {
        api_key: Option<&'a str>,
    },
    Guarded {
        owner_id: u64,
        generation: u64,
        api_key: Option<&'a str>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct SourceKeyInput<'a> {
    pub route: &'a str,
    pub api_backend: ApiBackend,
    pub base_url: &'a str,
    pub models_url: Option<&'a str>,
    pub models_inherit_request_config: bool,
    pub query_params: &'a [(String, String)],
    pub header_values: HeaderValues,
    pub headers: &'a [(String, String)],
    pub command_cwd: Option<&'a Path>,
    pub auth_scheme: AuthScheme,
    pub auth: AuthOrigin<'a>,
    pub endpoint_generation: u64,
}

impl<'a> SourceKeyInput<'a> {
    pub(crate) fn from_endpoint(
        route: &'a str,
        endpoint: &'a EndpointUpdate,
        endpoint_generation: u64,
        auth: AuthOrigin<'a>,
    ) -> Self {
        Self {
            route,
            api_backend: endpoint.api_backend,
            base_url: &endpoint.base_url,
            models_url: endpoint.models_url.as_deref(),
            models_inherit_request_config: endpoint.models_inherit_request_config,
            query_params: &endpoint.query_params,
            header_values: endpoint.header_values,
            headers: &endpoint.headers,
            command_cwd: endpoint.command_cwd.as_deref(),
            auth_scheme: endpoint.auth_scheme,
            auth,
            endpoint_generation,
        }
    }

    pub(crate) fn from_config(
        route: &'a str,
        config: &'a SamplerConfig,
        auth: AuthOrigin<'a>,
    ) -> Self {
        Self {
            route,
            api_backend: config.api_backend,
            base_url: &config.base_url,
            models_url: config.models_url.as_deref(),
            models_inherit_request_config: config.models_inherit_request_config,
            query_params: &config.query_params,
            header_values: config.header_values,
            headers: &config.headers,
            command_cwd: config.command_cwd.as_deref(),
            auth_scheme: config.auth_scheme,
            auth,
            endpoint_generation: config.generation,
        }
    }
}

const TAG_STR: u8 = 0x01;
const TAG_BYTES: u8 = 0x02;
const TAG_OPT_NONE: u8 = 0x03;
const TAG_OPT_SOME: u8 = 0x04;
const TAG_BOOL: u8 = 0x05;
const TAG_U8: u8 = 0x06;
const TAG_U64: u8 = 0x07;
const TAG_PAIRS: u8 = 0x08;
const TAG_AUTH_NATIVE: u8 = 0x09;
const TAG_AUTH_GUARDED: u8 = 0x0a;

fn write_len_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn write_str(hasher: &mut Sha256, field_id: u8, value: &str) {
    hasher.update([field_id, TAG_STR]);
    write_len_bytes(hasher, value.as_bytes());
}

fn write_opt_str(hasher: &mut Sha256, field_id: u8, value: Option<&str>) {
    hasher.update([field_id]);
    match value {
        Some(value) => {
            hasher.update([TAG_OPT_SOME, TAG_STR]);
            write_len_bytes(hasher, value.as_bytes());
        }
        None => hasher.update([TAG_OPT_NONE]),
    }
}

fn write_opt_bytes(hasher: &mut Sha256, field_id: u8, value: Option<&[u8]>) {
    hasher.update([field_id]);
    match value {
        Some(value) => {
            hasher.update([TAG_OPT_SOME, TAG_BYTES]);
            write_len_bytes(hasher, value);
        }
        None => hasher.update([TAG_OPT_NONE]),
    }
}

fn write_bool(hasher: &mut Sha256, field_id: u8, value: bool) {
    hasher.update([field_id, TAG_BOOL, u8::from(value)]);
}

fn write_u8(hasher: &mut Sha256, field_id: u8, value: u8) {
    hasher.update([field_id, TAG_U8, value]);
}

fn write_u64(hasher: &mut Sha256, field_id: u8, value: u64) {
    hasher.update([field_id, TAG_U64]);
    hasher.update(value.to_le_bytes());
}

fn write_opt_u64(hasher: &mut Sha256, field_id: u8, value: Option<u64>) {
    hasher.update([field_id]);
    match value {
        Some(value) => {
            hasher.update([TAG_OPT_SOME, TAG_U64]);
            hasher.update(value.to_le_bytes());
        }
        None => hasher.update([TAG_OPT_NONE]),
    }
}

fn write_pairs(hasher: &mut Sha256, field_id: u8, pairs: &[(String, String)]) {
    hasher.update([field_id, TAG_PAIRS]);
    hasher.update((pairs.len() as u64).to_le_bytes());
    for (key, value) in pairs {
        hasher.update([TAG_STR]);
        write_len_bytes(hasher, key.as_bytes());
        hasher.update([TAG_STR]);
        write_len_bytes(hasher, value.as_bytes());
    }
}

fn resolved_catalog_target(
    base_url: &str,
    models_url: Option<&str>,
    models_inherit_request_config: bool,
    query_params: &[(String, String)],
) -> (bool, Option<String>) {
    match models_url {
        Some(models_url) => match same_origin(base_url, models_url) {
            Ok(same_origin) => {
                let inherit = same_origin || models_inherit_request_config;
                let params = if inherit { query_params } else { &[] };
                let url = endpoint_url(models_url, "", params).ok();
                (inherit, url)
            }
            Err(_) => (models_inherit_request_config, None),
        },
        None => (true, endpoint_url(base_url, "/models", query_params).ok()),
    }
}

pub(crate) fn source_fingerprint(input: &SourceKeyInput<'_>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"tandrio.sampler.window_source.v1");

    let (effective_inherit, actual_catalog_url) = resolved_catalog_target(
        input.base_url,
        input.models_url,
        input.models_inherit_request_config,
        input.query_params,
    );
    let header_policy = match input.header_values {
        HeaderValues::Literal => 0,
        HeaderValues::Config => 1,
    };
    let dynamic_headers = input.header_values.may_resolve_credentials(input.headers);

    write_str(&mut hasher, 1, input.route);
    write_str(&mut hasher, 2, input.api_backend.as_str());
    write_str(&mut hasher, 3, input.base_url);
    write_opt_str(&mut hasher, 4, input.models_url);
    write_opt_str(&mut hasher, 5, actual_catalog_url.as_deref());
    write_bool(&mut hasher, 6, input.models_inherit_request_config);
    write_bool(&mut hasher, 7, effective_inherit);
    write_pairs(&mut hasher, 8, input.query_params);
    write_u8(&mut hasher, 9, header_policy);
    write_pairs(&mut hasher, 10, input.headers);
    write_opt_bytes(
        &mut hasher,
        11,
        input
            .command_cwd
            .map(|cwd| cwd.as_os_str().as_encoded_bytes()),
    );
    write_str(&mut hasher, 12, input.auth_scheme.as_str());

    hasher.update([13]);
    match input.auth {
        AuthOrigin::Native { api_key } => {
            hasher.update([TAG_AUTH_NATIVE]);
            write_opt_str(&mut hasher, 14, api_key);
        }
        AuthOrigin::Guarded {
            owner_id,
            generation,
            api_key,
        } => {
            hasher.update([TAG_AUTH_GUARDED]);
            write_u64(&mut hasher, 14, owner_id);
            write_u64(&mut hasher, 15, generation);
            write_opt_str(&mut hasher, 18, api_key);
        }
    }

    write_bool(&mut hasher, 16, dynamic_headers);
    write_opt_u64(
        &mut hasher,
        17,
        dynamic_headers.then_some(input.endpoint_generation),
    );

    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WindowCard;
    use protocol::ProviderScope;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::time::Instant;

    fn sample_config() -> SamplerConfig {
        SamplerConfig {
            base_url: "https://api.example.com/v1".to_string(),
            api_key: Some("secret-key".to_string()),
            model: "model-a".to_string(),
            api_backend: ApiBackend::Responses,
            auth_scheme: AuthScheme::Bearer,
            headers: vec![("X-Custom".to_string(), "literal-val".to_string())],
            header_values: HeaderValues::Literal,
            command_cwd: Some(PathBuf::from("/tmp/work")),
            query_params: vec![("api-version".to_string(), "2026-01".to_string())],
            context_window: 128_000,
            context_window_overridden: false,
            max_completion_tokens: 4_096,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: true,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: true,
            accepts_images: true,
            generation: 0,
            provider_scope: ProviderScope::new(ApiBackend::Responses, "primary", "model-a"),
        }
    }

    #[test]
    fn window_book_expires_by_kind() {
        let mut b = WindowBook::default();
        let mut keys = Sources::default();
        assert!(keys.intern("p", [0; 32]) == keys.intern("p", [0; 32]));
        assert!(keys.intern("p", [0; 32]) != keys.intern("q", [0; 32]));
        assert!(keys.intern("p", [0; 32]) != keys.intern("p", [1; 32]));
        let t = Instant::now();
        let k = SourceId(1);
        b.merge(
            k,
            "B",
            WindowCard {
                runtime: Some(81920),
                catalog: Some(262144),
                lazy: true,
                unloaded: false,
            },
            t,
        );
        b.merge(
            k,
            "B",
            WindowCard {
                catalog: Some(128000),
                ..Default::default()
            },
            t + Duration::from_secs(1),
        );
        let get = |s, e, dt| b.get(s, "B", e, t + dt).map(|v| v.tokens);
        assert_eq!(get(k, None, TTL - Duration::from_nanos(1)), Some(81920));
        assert_eq!(get(k, None, TTL), Some(128000));
        assert_eq!(get(k, None, TTL + Duration::from_secs(1)), None);
        assert_eq!(get(SourceId(2), None, Duration::ZERO), None);
        assert_eq!(get(k, Some(0), TTL), None);
        assert_eq!(get(k, Some(256000), TTL), Some(256000));
    }

    #[test]
    fn window_book_unloaded_clears_runtime_and_ignores_zeros() {
        let mut book = WindowBook::default();
        let t = Instant::now();
        let s = SourceId(7);

        book.merge(
            s,
            "M",
            WindowCard {
                catalog: Some(200_000),
                runtime: Some(64_000),
                lazy: true,
                unloaded: false,
            },
            t,
        );
        assert_eq!(
            book.get(s, "M", None, t),
            Some(WindowValue {
                tokens: 64_000,
                kind: WindowKind::Runtime,
            })
        );

        // Zero values must not clobber valid cached entries; unloaded clears runtime only.
        book.merge(
            s,
            "M",
            WindowCard {
                catalog: Some(0),
                runtime: Some(96_000),
                lazy: false,
                unloaded: true,
            },
            t + Duration::from_secs(5),
        );
        assert_eq!(
            book.get(s, "M", None, t + Duration::from_secs(5)),
            Some(WindowValue {
                tokens: 200_000,
                kind: WindowKind::Catalog,
            })
        );
    }

    #[test]
    fn recheck_waits_and_claims_once() {
        let mut e = Entry {
            lazy: true,
            ..Default::default()
        };
        assert!(!e.claim(true, true, Some(WindowKind::Catalog)));
        assert!(e.claim(true, false, Some(WindowKind::Catalog)));
        assert!(!e.claim(true, false, None));
        let mut b = Entry::default();
        assert!(!b.claim(true, false, Some(WindowKind::Catalog)));
        assert!(!b.claim(false, false, None));
    }

    #[test]
    fn window_book_drops_unloaded_instance() {
        let mut b = WindowBook::default();
        let k = SourceId(7);
        let t = Instant::now();
        b.merge(
            k,
            "A",
            WindowCard {
                catalog: Some(262144),
                runtime: Some(81920),
                lazy: true,
                unloaded: false,
            },
            t,
        );
        assert_eq!(b.get(k, "A", None, t).unwrap().tokens, 81920);
        b.merge(
            k,
            "A",
            WindowCard {
                unloaded: true,
                lazy: true,
                ..Default::default()
            },
            t,
        );
        assert_eq!(b.get(k, "A", None, t).unwrap().tokens, 262144);

        // Table-driven transition checks: loaded 81920 -> not-loaded -> catalog 262144.
        let cases = [
            (
                "unloaded_falls_back_to_prior_catalog",
                WindowCard {
                    unloaded: true,
                    lazy: true,
                    ..Default::default()
                },
                Duration::from_secs(1),
                Some((262144, WindowKind::Catalog)),
            ),
            (
                "unloaded_ignores_runtime_in_same_card",
                WindowCard {
                    runtime: Some(65536),
                    unloaded: true,
                    lazy: true,
                    ..Default::default()
                },
                Duration::from_secs(1),
                Some((262144, WindowKind::Catalog)),
            ),
            (
                "stale_unloaded_does_not_clear_newer_runtime",
                WindowCard {
                    unloaded: true,
                    lazy: true,
                    ..Default::default()
                },
                Duration::ZERO,
                Some((81920, WindowKind::Runtime)),
            ),
            (
                "unloaded_without_catalog_returns_none",
                WindowCard {
                    unloaded: true,
                    lazy: true,
                    ..Default::default()
                },
                Duration::from_secs(2),
                None,
            ),
        ];
        for (name, second, dt, expected) in cases {
            let mut book = WindowBook::default();
            let base = Instant::now();
            let catalog = if name == "unloaded_without_catalog_returns_none" {
                None
            } else {
                Some(262144)
            };
            let loaded_at = if name == "stale_unloaded_does_not_clear_newer_runtime" {
                base + Duration::from_secs(5)
            } else {
                base
            };
            book.merge(
                k,
                "A",
                WindowCard {
                    catalog,
                    runtime: Some(81920),
                    lazy: true,
                    unloaded: false,
                },
                loaded_at,
            );
            assert_eq!(
                book.get(k, "A", None, loaded_at).unwrap().tokens,
                81920,
                "{name}"
            );
            book.merge(k, "A", second, base + dt);
            let actual = book
                .get(k, "A", None, loaded_at + dt)
                .map(|v| (v.tokens, v.kind));
            assert_eq!(actual, expected, "{name}");
        }
    }

    #[test]
    fn window_book_claim_recheck_consumes_first_and_survives_ttl_expiry() {
        let mut book = WindowBook::default();
        let s = SourceId(3);
        let t = Instant::now();

        // Regular non-lazy catalog consumes first_consumed without marking rechecked.
        book.merge(
            s,
            "regular",
            WindowCard {
                catalog: Some(128_000),
                lazy: false,
                ..Default::default()
            },
            t,
        );
        assert!(!book.claim_recheck(s, "regular", true, false, t));
        assert_eq!(book.recheck_state(s, "regular"), (true, false));
        // Even after TTL expires (kind == None), first_consumed prevents turning refresh into recheck.
        assert!(!book.claim_recheck(s, "regular", true, false, t + TTL + Duration::from_secs(1)));
        assert_eq!(book.recheck_state(s, "regular"), (true, false));

        // Sibling entry never touched by "regular".
        assert_eq!(book.recheck_state(s, "sibling"), (false, false));
        assert!(book.claim_recheck(s, "sibling", true, false, t));
        assert_eq!(book.recheck_state(s, "sibling"), (true, true));
        assert!(!book.claim_recheck(s, "sibling", true, false, t + TTL + Duration::from_secs(1)));
    }

    #[test]
    fn sources_intern_retains_route_sources_across_switches_and_guards_overflow() {
        let mut sources = Sources::default();
        let fp_a = [0xaa; 32];
        let fp_b = [0xbb; 32];

        let a1 = sources.intern("route-a", fp_a).expect("intern A");
        let b1 = sources.intern("route-b", fp_b).expect("intern B");
        let a2 = sources.intern("route-a", fp_a).expect("re-intern A");
        assert_eq!(a1, a2);
        assert_ne!(a1, b1);

        let same_fp_other_route = sources.intern("route-b", fp_a).expect("other route");
        assert_ne!(a1, same_fp_other_route);

        let debug = format!("{sources:?}");
        assert!(!debug.contains("aa"));
        assert!(!debug.contains("bb"));

        sources.next = u64::MAX;
        assert_eq!(sources.intern("route-c", [0xcc; 32]), None);
        // Existing interned entries still resolve even when allocator is saturated.
        assert_eq!(sources.intern("route-a", fp_a), Some(a1));
    }

    #[test]
    fn source_fingerprint_isolates_source_fields_and_excludes_model_and_windows() {
        let base = sample_config();
        let fp = |cfg: &SamplerConfig, route: &str, auth: AuthOrigin<'_>| {
            source_fingerprint(&SourceKeyInput::from_config(route, cfg, auth))
        };

        let native_auth = AuthOrigin::Native {
            api_key: base.api_key.as_deref(),
        };
        let baseline = fp(&base, "primary", native_auth);

        // Model ID, mutable windows, max output tokens, and generation (with literal headers)
        // must not change the source key.
        let mut switched_model = base.clone();
        switched_model.model = "model-b".to_string();
        switched_model.context_window = 64_000;
        switched_model.max_completion_tokens = 16_384;
        switched_model.generation = 42;
        switched_model.provider_scope =
            ProviderScope::new(ApiBackend::Responses, "primary", "model-b");
        assert_eq!(
            baseline,
            fp(
                &switched_model,
                "primary",
                AuthOrigin::Native {
                    api_key: switched_model.api_key.as_deref(),
                }
            )
        );

        // EndpointUpdate helper agrees with SamplerConfig helper.
        let endpoint = EndpointUpdate::from_config(&switched_model);
        assert_eq!(
            baseline,
            source_fingerprint(&SourceKeyInput::from_endpoint(
                "primary",
                &endpoint,
                switched_model.generation,
                AuthOrigin::Native {
                    api_key: endpoint.api_key.as_deref(),
                },
            ))
        );

        // Each identifying dimension must produce a distinct fingerprint.
        assert_ne!(baseline, fp(&base, "secondary", native_auth));

        let mut changed_backend = base.clone();
        changed_backend.api_backend = ApiBackend::ChatCompletions;
        assert_ne!(baseline, fp(&changed_backend, "primary", native_auth));

        let mut changed_base_url = base.clone();
        changed_base_url.base_url = "https://other.example.com/v1".to_string();
        assert_ne!(baseline, fp(&changed_base_url, "primary", native_auth));

        let mut changed_models_url = base.clone();
        changed_models_url.models_url = Some("https://catalog.example.com/models".to_string());
        assert_ne!(baseline, fp(&changed_models_url, "primary", native_auth));

        let mut changed_inherit = changed_models_url.clone();
        changed_inherit.models_inherit_request_config = true;
        assert_ne!(
            fp(&changed_models_url, "primary", native_auth),
            fp(&changed_inherit, "primary", native_auth)
        );

        let mut changed_query = base.clone();
        changed_query
            .query_params
            .push(("extra".to_string(), "1".to_string()));
        assert_ne!(baseline, fp(&changed_query, "primary", native_auth));

        let mut changed_header_policy = base.clone();
        changed_header_policy.header_values = HeaderValues::Config;
        assert_ne!(baseline, fp(&changed_header_policy, "primary", native_auth));

        let mut changed_headers = base.clone();
        changed_headers
            .headers
            .push(("X-Two".to_string(), "v2".to_string()));
        assert_ne!(baseline, fp(&changed_headers, "primary", native_auth));

        let mut changed_cwd = base.clone();
        changed_cwd.command_cwd = Some(PathBuf::from("/tmp/other"));
        assert_ne!(baseline, fp(&changed_cwd, "primary", native_auth));

        let mut changed_scheme = base.clone();
        changed_scheme.auth_scheme = AuthScheme::XApiKey;
        assert_ne!(baseline, fp(&changed_scheme, "primary", native_auth));

        let rotated_key = fp(
            &base,
            "primary",
            AuthOrigin::Native {
                api_key: Some("rotated-secret"),
            },
        );
        assert_ne!(baseline, rotated_key);

        let guarded_g1 = fp(
            &base,
            "primary",
            AuthOrigin::Guarded {
                owner_id: 100,
                generation: 1,
                api_key: base.api_key.as_deref(),
            },
        );
        let guarded_g2 = fp(
            &base,
            "primary",
            AuthOrigin::Guarded {
                owner_id: 100,
                generation: 2,
                api_key: base.api_key.as_deref(),
            },
        );
        let guarded_other_source = fp(
            &base,
            "primary",
            AuthOrigin::Guarded {
                owner_id: 200,
                generation: 1,
                api_key: base.api_key.as_deref(),
            },
        );
        assert_ne!(baseline, guarded_g1);
        assert_ne!(guarded_g1, guarded_g2);
        assert_ne!(guarded_g1, guarded_other_source);

        // Dynamic Config headers cannot prove validity across generations, so generation bumps isolate.
        let mut dynamic = base.clone();
        dynamic.header_values = HeaderValues::Config;
        dynamic.headers = vec![("Authorization".to_string(), "!fetch-token".to_string())];
        let mut dynamic_next_gen = dynamic.clone();
        dynamic_next_gen.generation = 1;
        assert_ne!(
            fp(&dynamic, "primary", native_auth),
            fp(&dynamic_next_gen, "primary", native_auth)
        );
    }

    #[test]
    fn guarded_auth_origin_isolates_owner_id_generation_and_api_key() {
        let base = sample_config();
        let fp = |auth: AuthOrigin<'_>| {
            source_fingerprint(&SourceKeyInput::from_config("primary", &base, auth))
        };

        let key_a = fp(AuthOrigin::Guarded {
            owner_id: 1,
            generation: 7,
            api_key: Some("cred-a"),
        });
        let key_a_repeat = fp(AuthOrigin::Guarded {
            owner_id: 1,
            generation: 7,
            api_key: Some("cred-a"),
        });
        let key_b = fp(AuthOrigin::Guarded {
            owner_id: 1,
            generation: 7,
            api_key: Some("cred-b"),
        });
        let key_none = fp(AuthOrigin::Guarded {
            owner_id: 1,
            generation: 7,
            api_key: None,
        });
        let other_owner = fp(AuthOrigin::Guarded {
            owner_id: 2,
            generation: 7,
            api_key: Some("cred-a"),
        });

        assert_eq!(key_a, key_a_repeat);
        assert_ne!(key_a, key_b);
        assert_ne!(key_a, key_none);
        assert_ne!(key_b, key_none);
        assert_ne!(key_a, other_owner);
    }

    #[tokio::test]
    async fn sampler_handle_shares_window_book_and_sources_per_instance() {
        let mut cfg = sample_config();
        cfg.model_discovery = false;

        let handle_a = crate::SamplerHandle::spawn(cfg.clone());
        let clone_a = handle_a.clone();
        let handle_b = crate::SamplerHandle::spawn(cfg.clone());

        let fp = source_fingerprint(&SourceKeyInput::from_config(
            "primary",
            &cfg,
            AuthOrigin::Native {
                api_key: cfg.api_key.as_deref(),
            },
        ));
        let now = Instant::now();
        let source_id = {
            let mut runtime = crate::handle::lock_runtime(&handle_a.runtime);
            let id = runtime
                .sources
                .intern("primary", fp)
                .expect("intern in handle_a");
            runtime.book.merge(
                id,
                "model-a",
                WindowCard {
                    catalog: Some(128_000),
                    ..Default::default()
                },
                now,
            );
            id
        };

        // Cloned handles share the same session-scoped book and sources.
        {
            let runtime = crate::handle::lock_runtime(&clone_a.runtime);
            assert_eq!(
                runtime.book.get(source_id, "model-a", None, now),
                Some(WindowValue {
                    tokens: 128_000,
                    kind: WindowKind::Catalog,
                })
            );
        }

        // A separate SamplerHandle instance has an isolated empty book/sources.
        {
            let runtime = crate::handle::lock_runtime(&handle_b.runtime);
            assert_eq!(runtime.book.get(source_id, "model-a", None, now), None);
        }
    }

    #[tokio::test]
    async fn preview_model_windows_reads_cached_runtime_catalog_and_respects_explicit() {
        let mut cfg = sample_config();
        cfg.model_discovery = false;
        cfg.context_window = crate::DEFAULT_CONTEXT_WINDOW;
        cfg.context_window_overridden = false;
        let handle = crate::SamplerHandle::spawn_named(cfg.clone(), "primary".into());
        let mut rx = handle.model_windows();
        let before = *rx.borrow_and_update();

        let target = crate::EndpointUpdate::from_config(&cfg);
        let fp = source_fingerprint(&SourceKeyInput::from_endpoint(
            "primary",
            &target,
            0,
            AuthOrigin::Native {
                api_key: target.api_key.as_deref(),
            },
        ));
        let now = Instant::now();
        {
            let mut rt = crate::handle::lock_runtime(&handle.runtime);
            let id = rt.sources.intern("primary", fp).expect("intern source");
            rt.book.merge_at(
                id,
                "catalog-only",
                WindowCard {
                    catalog: Some(128_000),
                    ..Default::default()
                },
                now,
            );
            rt.book.merge_at(
                id,
                "runtime-wins",
                WindowCard {
                    catalog: Some(128_000),
                    runtime: Some(192_000),
                    ..Default::default()
                },
                now,
            );
            rt.book.merge_at(
                id,
                "expired",
                WindowCard {
                    catalog: Some(64_000),
                    ..Default::default()
                },
                now - TTL - std::time::Duration::from_secs(1),
            );
        }

        let mut catalog_target = target.clone();
        catalog_target.model = "catalog-only".into();
        assert_eq!(
            handle.preview_model_windows("primary", &catalog_target),
            crate::ModelWindows {
                context_window: 128_000,
                context_window_known: true,
                max_completion_tokens: catalog_target.max_completion_tokens,
            }
        );
        let catalog_preview = handle.preview_windows("primary", &catalog_target);
        assert_eq!(catalog_preview.window_kind, Some(WindowKind::Catalog));
        assert!(catalog_preview.valid_until.is_some());

        let mut runtime_target = target.clone();
        runtime_target.model = "runtime-wins".into();
        assert_eq!(
            handle.preview_model_windows("primary", &runtime_target),
            crate::ModelWindows {
                context_window: 192_000,
                context_window_known: true,
                max_completion_tokens: runtime_target.max_completion_tokens,
            }
        );
        let runtime_preview = handle.preview_windows("primary", &runtime_target);
        assert_eq!(runtime_preview.window_kind, Some(WindowKind::Runtime));
        assert!(runtime_preview.valid_until.is_some());

        // Explicit override wins over cached entries, and explicit 0 does not fall through.
        let mut explicit_target = runtime_target.clone();
        explicit_target.context_window = 50_000;
        explicit_target.context_window_overridden = true;
        assert_eq!(
            handle.preview_model_windows("primary", &explicit_target),
            crate::ModelWindows {
                context_window: 50_000,
                context_window_known: true,
                max_completion_tokens: explicit_target.max_completion_tokens,
            }
        );
        let explicit_preview = handle.preview_windows("primary", &explicit_target);
        assert_eq!(explicit_preview.window_kind, Some(WindowKind::Explicit));
        assert!(explicit_preview.valid_until.is_none());
        explicit_target.context_window = 0;
        assert_eq!(
            handle.preview_model_windows("primary", &explicit_target),
            crate::ModelWindows {
                context_window: crate::DEFAULT_CONTEXT_WINDOW,
                context_window_known: false,
                max_completion_tokens: explicit_target.max_completion_tokens,
            }
        );

        // Expired entry and mismatched source-isolation fields stay unknown.
        let mut expired_target = target.clone();
        expired_target.model = "expired".into();
        assert_eq!(
            handle.preview_model_windows("primary", &expired_target),
            crate::ModelWindows {
                context_window: crate::DEFAULT_CONTEXT_WINDOW,
                context_window_known: false,
                max_completion_tokens: expired_target.max_completion_tokens,
            }
        );
        let unknown_preview = handle.preview_windows("primary", &expired_target);
        assert_eq!(unknown_preview.window_kind, None);
        assert!(unknown_preview.valid_until.is_none());
        assert!(
            !handle
                .preview_model_windows("other-route", &runtime_target)
                .context_window_known
        );
        let mut diff_header_values = runtime_target.clone();
        diff_header_values.header_values = HeaderValues::Config;
        assert!(
            !handle
                .preview_model_windows("primary", &diff_header_values)
                .context_window_known
        );
        let mut diff_inherit = runtime_target.clone();
        diff_inherit.models_inherit_request_config = !diff_inherit.models_inherit_request_config;
        assert!(
            !handle
                .preview_model_windows("primary", &diff_inherit)
                .context_window_known
        );

        // Pure read-only: active_windows and watch stay unchanged.
        assert_eq!(handle.active_windows(), before);
        assert!(!rx.has_changed().unwrap());
    }

    #[tokio::test]
    async fn preview_model_windows_reads_guarded_directory_seed_without_mutating() {
        struct SeedAccess {
            owner: crate::SamplingOwner,
            seed: crate::DirectorySeed,
        }
        impl crate::SamplingAccess for SeedAccess {
            fn owner(&self) -> crate::SamplingOwner {
                self.owner.clone()
            }
            fn begin_turn(
                &self,
                _scope: &protocol::ProviderScope,
            ) -> Result<crate::SamplingPermit, crate::SamplingAccessError> {
                Err(crate::SamplingAccessError::AuthRequired)
            }
            fn is_current(&self, _permit: &crate::SamplingPermit) -> bool {
                true
            }
            fn directory_seed(
                &self,
                scope: &protocol::ProviderScope,
            ) -> Option<crate::DirectorySeed> {
                (scope.provider_id == "remote" && scope.model == "seeded-model")
                    .then(|| self.seed.clone())
            }
        }

        let mut cfg = sample_config();
        cfg.model_discovery = false;
        cfg.context_window = crate::DEFAULT_CONTEXT_WINDOW;
        cfg.context_window_overridden = false;
        let observed_at = Instant::now();
        let authority = std::sync::Arc::new(crate::SamplingAuthority::new());
        let access = std::sync::Arc::new(SeedAccess {
            owner: authority.owner(),
            seed: crate::DirectorySeed {
                auth_generation: 3,
                observed_at,
                cards: std::collections::BTreeMap::from([(
                    "seeded-model".into(),
                    WindowCard {
                        catalog: Some(160_000),
                        ..Default::default()
                    },
                )]),
                refresh_allowed: false,
            },
        });
        let handle = crate::SamplerHandle::spawn_with_access(cfg.clone(), access);
        let before = handle.active_windows();

        let mut target = crate::EndpointUpdate::from_config(&cfg);
        target.model = "seeded-model".into();
        let preview = handle.preview_model_windows("remote", &target);
        assert_eq!(
            preview,
            crate::ModelWindows {
                context_window: 160_000,
                context_window_known: true,
                max_completion_tokens: target.max_completion_tokens,
            }
        );
        assert_eq!(handle.active_windows(), before);
        assert!(crate::handle::lock_runtime(&handle.runtime)
            .imported_seeds
            .is_empty());
    }
}
