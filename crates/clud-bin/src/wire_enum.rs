//! Open closed-sets: domain enums whose unknown wire text survives (#3553).
//!
//! [`wire_enum!`] is for values that cross a boundary clud does not fully own
//! (persisted files, daemon IPC between clud versions, HTTP and provider
//! payloads). The known strings become variants; anything else is kept verbatim
//! in `Other`, so decoding never fails on a value a newer peer invented and
//! encoding writes back the exact bytes. A set clud alone produces and reads
//! should be a plain enum with a serde derive instead.

/// Declare an enum of known wire strings plus an `Other(String)` fallback.
///
/// The generated type serializes as a bare string. Its `Default` is the empty
/// string, matching what a `#[serde(default)] String` field decoded to.
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $( $(#[$variant_meta:meta])* $variant:ident = $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        $vis enum $name {
            $( $(#[$variant_meta])* $variant, )+
            /// Any other text, preserved exactly.
            Other(String),
        }

        impl $name {
            /// The exact wire text. Not named `as_str`, so a reader (and the
            /// `serde_json::Value` ratchet) can tell it from a JSON lookup.
            #[must_use]
            $vis const fn wire(&self) -> &str {
                match self {
                    $( Self::$variant => $text, )+
                    Self::Other(other) => String::as_str(other),
                }
            }
        }

        impl From<&str> for $name {
            fn from(raw: &str) -> Self {
                match raw {
                    $( $text => Self::$variant, )+
                    other => Self::Other(other.to_owned()),
                }
            }
        }

        impl From<String> for $name {
            fn from(raw: String) -> Self {
                match &*raw {
                    $( $text => Self::$variant, )+
                    _ => Self::Other(raw),
                }
            }
        }

        impl std::str::FromStr for $name {
            type Err = std::convert::Infallible;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                Ok(Self::from(raw))
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::Other(String::new())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.pad(self.wire())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.wire())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                <String as serde::Deserialize>::deserialize(deserializer).map(Self::from)
            }
        }

        /// Tests may compare against the wire text; production code matches
        /// on variants so a typo cannot compile.
        #[cfg(test)]
        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.wire() == *other
            }
        }

        #[cfg(test)]
        impl $name {
            /// Every known variant with the text it was declared with.
            $vis fn known() -> Vec<(Self, &'static str)> {
                vec![$( (Self::$variant, $text) ),+]
            }
        }
    };
}

pub(crate) use wire_enum;

/// Assert that every declared variant of a [`wire_enum!`] type, plus an
/// unknown and an empty value, decodes and re-encodes byte for byte.
#[cfg(test)]
pub(crate) fn assert_wire_round_trip<T>(known: Vec<(T, &'static str)>)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    T: for<'a> From<&'a str>,
{
    let expected = known
        .into_iter()
        .chain(["from-a-newer-clud", " Mixed Case ", ""].map(|raw| (T::from(raw), raw)));
    for (value, text) in expected {
        let wire = serde_json::to_string(text).expect("encode text");
        let decoded: T = serde_json::from_str(&wire).expect("decode wire text");
        assert_eq!(decoded, value, "{text:?}");
        assert_eq!(
            serde_json::to_string(&decoded).expect("encode value"),
            wire,
            "{text:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::assert_wire_round_trip;

    macro_rules! round_trip {
        ($($name:ident: $ty:ty),+ $(,)?) => {$(
            #[test]
            fn $name() {
                assert_wire_round_trip(<$ty>::known());
            }
        )+};
    }

    round_trip! {
        harness_name: crate::backend::HarnessName,
        hook_event: crate::hook_event::HookEvent,
        permission_mode: crate::loop_plan_mode::PermissionMode,
        responses_event_type: crate::codex_sse::ResponsesEventType,
        gemini_role: crate::gemini_ingress::GeminiRole,
        message_block_kind: crate::gemini_ingress::MessageBlockKind,
        provider_name: crate::backend::ProviderName,
        gc_kind: crate::gc::GcKind,
        gc_row_state: crate::daemon::GcRowState,
        target_status: crate::gc::target_size_cache::TargetStatus,
        board_lease_state: crate::daemon::BoardLeaseState,
        api_event_kind: crate::daemon::api_sessions::ApiEventKind,
        gh_state: crate::loop_spec::GhState,
        tool_event_kind: crate::tool_run::ToolEventKind,
        gh_broker_reply: crate::gh_broker::ReplyOutcome,
        crash_role: crate::crash_report::CrashRole,
        record_kind: crate::session_history::transcript::RecordKind,
        route_provider: crate::session_history::index::RouteProvider,
        message_role: crate::codex_translate::MessageRole,
        system_block_kind: crate::codex_translate::SystemBlockKind,
        location_kind: crate::codex_translate::LocationKind,
        tool_kind: crate::codex_translate::ToolKind,
        tool_choice_kind: crate::codex_translate::ToolChoiceKind,
        thinking_kind: crate::codex_translate::ThinkingKind,
    }

    #[test]
    fn unknown_text_is_distinct_and_not_an_error_but_a_non_string_is() {
        use crate::gc::GcKind;
        assert_eq!(GcKind::from("tmp"), GcKind::Tmp);
        assert_eq!(GcKind::from("TMP"), GcKind::Other("TMP".into()));
        assert_eq!(GcKind::default(), GcKind::from(""));
        assert!(serde_json::from_str::<GcKind>("7").is_err());
        assert!(serde_json::from_str::<GcKind>("null").is_err());
        assert_eq!(format!("{:<5}|", GcKind::Tmp), "tmp  |");
    }
}
