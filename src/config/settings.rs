use crate::worker::backend::WorkerBackend;
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;

/// One dispatchable kind of PR that automatic dispatch may still
/// target when the master auto-resolve switch is ON (#43). These are
/// exactly the actionable Dashboard filter categories: `NeedsAttention`
/// is *any* actionable reason (including a lone review thread, which
/// matches none of the specific kinds), `CiFailed` /
/// `ChangesRequested` / `Conflicted` are the specific actionable
/// reasons. The non-actionable chips (Waiting, Ready for Review,
/// Ready to Merge, Unusual CI) are deliberately absent: `decide()`
/// can never dispatch on them alone, so offering them here would be
/// a misleading no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum AutoResolveKind {
    #[serde(rename = "needs_attention")]
    NeedsAttention,
    #[serde(rename = "ci_failed")]
    CiFailed,
    #[serde(rename = "changes_requested")]
    ChangesRequested,
    #[serde(rename = "conflicted")]
    Conflicted,
    /// Catch-all for unknown values in hand-edited `state.json`
    /// files: the manual `Deserialize` impl below maps anything
    /// unrecognised (unknown strings *and* non-string JSON values)
    /// here rather than failing the load, and `Settings::sanitize()`
    /// drops it. Never produced by the UI (`ALL` skips it) and never
    /// persisted once sanitised.
    Unknown,
}

/// Tolerant deserialization, mirroring `WorkerBackend`: known kind
/// names map to their variants; every other value — unknown strings,
/// numbers, booleans, null, arrays, objects — becomes `Unknown`
/// instead of an error, so a hand-edited `state.json` still loads
/// (and `sanitize()` then drops/falls back the unknown entries).
impl<'de> Deserialize<'de> for AutoResolveKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KindVisitor;

        impl<'de> Visitor<'de> for KindVisitor {
            type Value = AutoResolveKind;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an auto-resolve category name")
            }

            fn visit_str<E>(self, v: &str) -> Result<AutoResolveKind, E> {
                Ok(match v {
                    "needs_attention" => AutoResolveKind::NeedsAttention,
                    "ci_failed" => AutoResolveKind::CiFailed,
                    "changes_requested" => AutoResolveKind::ChangesRequested,
                    "conflicted" => AutoResolveKind::Conflicted,
                    _ => AutoResolveKind::Unknown,
                })
            }

            fn visit_string<E>(self, v: String) -> Result<AutoResolveKind, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&v)
            }

            fn visit_bool<E>(self, _v: bool) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_i64<E>(self, _v: i64) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_u64<E>(self, _v: u64) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_f64<E>(self, _v: f64) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_none<E>(self) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_unit<E>(self) -> Result<AutoResolveKind, E> {
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_some<D>(self, de: D) -> Result<AutoResolveKind, D::Error>
            where
                D: Deserializer<'de>,
            {
                AutoResolveKind::deserialize(de)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<AutoResolveKind, A::Error>
            where
                A: SeqAccess<'de>,
            {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(AutoResolveKind::Unknown)
            }

            fn visit_map<A>(self, mut map: A) -> Result<AutoResolveKind, A::Error>
            where
                A: MapAccess<'de>,
            {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(AutoResolveKind::Unknown)
            }
        }

        deserializer.deserialize_any(KindVisitor)
    }
}

impl AutoResolveKind {
    /// Every selectable kind, in Settings-row / canonical order.
    pub const ALL: [AutoResolveKind; 4] = [
        AutoResolveKind::NeedsAttention,
        AutoResolveKind::CiFailed,
        AutoResolveKind::ChangesRequested,
        AutoResolveKind::Conflicted,
    ];

    /// Chip wording, reused verbatim so the Settings rows read the
    /// same as the Dashboard filters they scope by.
    pub fn label(&self) -> &'static str {
        match self {
            AutoResolveKind::NeedsAttention => "Needs Attention",
            AutoResolveKind::CiFailed => "CI Failed",
            AutoResolveKind::ChangesRequested => "Changes Requested",
            AutoResolveKind::Conflicted => "Conflicted",
            AutoResolveKind::Unknown => "unknown",
        }
    }
}

/// Default scope: every dispatchable kind, i.e. today's behaviour
/// exactly (AUTO ON dispatches any actionable PR). Used both as the
/// `#[serde(default)]` for pre-#43 state files and by `sanitize()`
/// when hand-edited unknowns would otherwise empty the set.
pub fn default_auto_resolve_categories() -> Vec<AutoResolveKind> {
    AutoResolveKind::ALL.to_vec()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    pub worker_concurrency: usize,
    pub auto_round_limit: u32,
    pub poll_interval_seconds: u64,
    pub settlement_timeout_minutes: u64,
    /// Master switch for automatic dispatch. Defaults OFF: a missing
    /// field (pre-toggle `state.json` files) deserializes as `false`
    /// via plain `serde(default)`, matching `Default` below.
    #[serde(default)]
    pub auto_resolve_enabled: bool,
    /// Which kinds of PRs automatic dispatch may target while the
    /// master switch above is ON (#43). Any-match (union) semantics.
    /// Defaults to every dispatchable kind: a missing field
    /// (pre-#43 `state.json` files) deserializes as all kinds via
    /// `serde(default = …)`, matching `Default` below, so existing
    /// users keep today's behaviour. An explicit empty list means
    /// "no kind" (AUTO ON but nothing auto-dispatches); unknown
    /// hand-edited entries deserialize as `Unknown` and are dropped
    /// by `sanitize()`.
    #[serde(default = "default_auto_resolve_categories")]
    pub auto_resolve_categories: Vec<AutoResolveKind>,
    /// Which local agent CLI worker rounds spawn. Defaults to
    /// OpenCode: a missing field (pre-backend `state.json` files)
    /// deserializes as `OpenCode` via `serde(default)`, matching
    /// `Default` below. Unknown hand-edited values deserialize as
    /// `WorkerBackend::Unknown` and are normalised by `sanitize()`.
    #[serde(default)]
    pub worker_backend: WorkerBackend,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            worker_concurrency: 2,
            auto_round_limit: 3,
            poll_interval_seconds: 180,
            settlement_timeout_minutes: 30,
            auto_resolve_enabled: false,
            auto_resolve_categories: default_auto_resolve_categories(),
            worker_backend: WorkerBackend::OpenCode,
        }
    }
}

impl Settings {
    /// Clamp to sane ranges so a hand-edited state file cannot wedge the app.
    pub fn sanitize(&mut self) {
        self.worker_concurrency = self.worker_concurrency.clamp(1, 16);
        self.auto_round_limit = self.auto_round_limit.min(20);
        self.poll_interval_seconds = self.poll_interval_seconds.clamp(5, 3600);
        self.settlement_timeout_minutes = self.settlement_timeout_minutes.clamp(1, 1440);
        if self.worker_backend == WorkerBackend::Unknown {
            self.worker_backend = WorkerBackend::OpenCode;
        }
        // Auto-resolve scope (#43): drop unknown hand-edited entries,
        // dedup into canonical order. If unknowns were present and
        // that empties the set, the user most likely mistyped every
        // entry — fall back to the all-kinds default rather than
        // silently narrowing dispatch to nothing. An explicit empty
        // list (no unknowns) stays empty: "none" is a deliberate
        // choice made in Settings.
        let had_unknown = self
            .auto_resolve_categories
            .contains(&AutoResolveKind::Unknown);
        let mut cleaned = Vec::new();
        for kind in AutoResolveKind::ALL {
            if self.auto_resolve_categories.contains(&kind) {
                cleaned.push(kind);
            }
        }
        self.auto_resolve_categories = cleaned;
        if had_unknown && self.auto_resolve_categories.is_empty() {
            self.auto_resolve_categories = default_auto_resolve_categories();
        }
    }

    /// Whether `kind` is in the configured auto-resolve scope.
    pub fn auto_resolve_includes(&self, kind: AutoResolveKind) -> bool {
        self.auto_resolve_categories.contains(&kind)
    }

    /// True when the scope narrows dispatch below "any actionable":
    /// Needs Attention absent (including the explicit empty scope).
    pub fn auto_resolve_is_narrowed(&self) -> bool {
        !self.auto_resolve_includes(AutoResolveKind::NeedsAttention)
    }

    /// Human-readable scope for logs/status/details: `"none"` when
    /// empty, the all-actionable note when Needs Attention is
    /// selected, else the enabled kind labels joined with `", "`.
    pub fn auto_resolve_scope_label(&self) -> String {
        if self.auto_resolve_categories.is_empty() {
            return "none".to_string();
        }
        if self.auto_resolve_includes(AutoResolveKind::NeedsAttention) {
            return "Needs Attention (all actionable)".to_string();
        }
        self.auto_resolve_categories
            .iter()
            .filter(|k| **k != AutoResolveKind::Unknown)
            .map(|k| k.label())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Compact header suffix signalling a narrowed scope, e.g.
    /// `" (CI Failed)"` or `" (none)"`. `None` when the scope covers
    /// every actionable PR (Needs Attention selected), so the plain
    /// `AUTO ON` span stays unchanged then.
    pub fn auto_resolve_header_suffix(&self) -> Option<String> {
        if !self.auto_resolve_is_narrowed() {
            return None;
        }
        Some(format!(" ({})", self.auto_resolve_scope_label()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_spec() {
        let s = Settings::default();
        assert_eq!(s.worker_concurrency, 2);
        assert_eq!(s.auto_round_limit, 3);
        assert_eq!(s.poll_interval_seconds, 180);
        assert!(!s.auto_resolve_enabled);
        assert_eq!(
            s.auto_resolve_categories,
            default_auto_resolve_categories(),
            "default scope must preserve today's all-actionable behaviour"
        );
        assert!(!s.auto_resolve_is_narrowed());
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn sanitize_clamps() {
        let mut s = Settings {
            worker_concurrency: 0,
            auto_round_limit: 99,
            poll_interval_seconds: 1,
            settlement_timeout_minutes: 0,
            auto_resolve_enabled: false,
            auto_resolve_categories: vec![
                AutoResolveKind::CiFailed,
                AutoResolveKind::CiFailed,
                AutoResolveKind::Unknown,
            ],
            worker_backend: WorkerBackend::Unknown,
        };
        s.sanitize();
        assert_eq!(s.worker_concurrency, 1);
        assert_eq!(s.auto_round_limit, 20);
        assert_eq!(s.poll_interval_seconds, 5);
        assert_eq!(s.settlement_timeout_minutes, 1);
        assert!(!s.auto_resolve_enabled);
        assert_eq!(
            s.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed],
            "sanitize dedups and drops Unknowns"
        );
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn missing_auto_resolve_field_defaults_to_disabled() {
        // Pre-toggle state files have no such field; they load with
        // auto-resolve OFF, matching `Settings::default()`.
        let s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30}"#,
        )
        .unwrap();
        assert!(!s.auto_resolve_enabled);
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn sanitize_drops_unknowns_dedups_and_keeps_known() {
        let mut s = Settings {
            auto_resolve_categories: vec![
                AutoResolveKind::Conflicted,
                AutoResolveKind::Unknown,
                AutoResolveKind::CiFailed,
                AutoResolveKind::Conflicted,
                AutoResolveKind::Unknown,
            ],
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(
            s.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed, AutoResolveKind::Conflicted],
            "unknowns dropped, duplicates removed, canonical order"
        );
        assert!(s.auto_resolve_is_narrowed());
        assert_eq!(s.auto_resolve_scope_label(), "CI Failed, Conflicted");
        assert_eq!(
            s.auto_resolve_header_suffix().as_deref(),
            Some(" (CI Failed, Conflicted)")
        );
    }

    #[test]
    fn sanitize_unknown_only_scope_falls_back_to_default() {
        let mut s = Settings {
            auto_resolve_categories: vec![AutoResolveKind::Unknown],
            ..Default::default()
        };
        s.sanitize();
        assert_eq!(
            s.auto_resolve_categories,
            default_auto_resolve_categories(),
            "a mistyped-everything scope must not silently narrow to nothing"
        );
    }

    #[test]
    fn explicit_empty_scope_stays_empty_after_sanitize() {
        let mut s = Settings {
            auto_resolve_categories: vec![],
            ..Default::default()
        };
        s.sanitize();
        assert!(
            s.auto_resolve_categories.is_empty(),
            "explicit [] is deliberate"
        );
        assert!(s.auto_resolve_is_narrowed());
        assert_eq!(s.auto_resolve_scope_label(), "none");
        assert_eq!(s.auto_resolve_header_suffix().as_deref(), Some(" (none)"));
    }

    #[test]
    fn missing_categories_field_defaults_to_all_kinds() {
        // Pre-#43 state files have no such field; they load with the
        // full scope, matching `Settings::default()`.
        let s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_enabled":true}"#,
        )
        .unwrap();
        assert_eq!(s.auto_resolve_categories, default_auto_resolve_categories());
        assert!(!s.auto_resolve_is_narrowed());
        assert_eq!(s.auto_resolve_header_suffix(), None);
    }

    #[test]
    fn unknown_category_values_never_fail_load_and_fall_back() {
        // Unknown strings and non-string entries both deserialize as
        // Unknown; a scope made only of them falls back to the
        // default in sanitize(), a mixed scope keeps its known kinds.
        let mut s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_categories":["banana",42,null,true,["x"],{"k":1}]}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(s.auto_resolve_categories, default_auto_resolve_categories());

        let mut s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"auto_resolve_categories":["ci_failed","banana","conflicted","ci_failed"]}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(
            s.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed, AutoResolveKind::Conflicted]
        );
    }

    #[test]
    fn categories_roundtrip() {
        let s = Settings {
            auto_resolve_categories: vec![AutoResolveKind::CiFailed],
            ..Default::default()
        };
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains("\"ci_failed\""), "{text}");
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.auto_resolve_categories,
            vec![AutoResolveKind::CiFailed]
        );
    }

    #[test]
    fn unknown_backend_value_falls_back_after_sanitize() {
        // Unknown hand-edited values must not fail the whole state
        // load; sanitize() normalises them to the OpenCode default.
        let mut s: Settings = serde_json::from_str(
            r#"{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"worker_backend":"banana"}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(s.worker_backend, WorkerBackend::OpenCode);
    }

    #[test]
    fn non_string_backend_value_falls_back_after_sanitize() {
        // Hand-edited non-string values (number/null/bool) must not
        // fail the load either; they normalise like unknown strings.
        for value in ["42", "null", "true"] {
            let json = format!(
                r#"{{"worker_concurrency":3,"auto_round_limit":3,"poll_interval_seconds":15,"settlement_timeout_minutes":30,"worker_backend":{value}}}"#
            );
            let mut s: Settings = serde_json::from_str(&json).unwrap();
            s.sanitize();
            assert_eq!(
                s.worker_backend,
                WorkerBackend::OpenCode,
                "{value} must fall back to OpenCode"
            );
        }
    }

    #[test]
    fn backend_selection_roundtrips() {
        let s = Settings {
            worker_backend: WorkerBackend::Copilot,
            ..Default::default()
        };
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.worker_backend, WorkerBackend::Copilot);
    }
}
