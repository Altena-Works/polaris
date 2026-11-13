//! Conversation-owned settings, independent draft and revision-bound goals.
//! Management effects serialize publication; a repeated or unknown operation
//! never republishes the conversation marker.

use crate::{
    conversation_state::{ConversationSnapshot, ConversationStateV2, HistoryMode, content_hash},
    desktop_store::SavedGoal,
    session_store::PersistedSession,
};
use polaris_desktop_protocol::ids::DecimalU64;
pub use polaris_desktop_protocol::request::GoalOperation as GoalOperationV1;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;

/// Matches the ordinary admitted input bound. Drafts never enter raw history.
pub const MAX_DRAFT_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMemoryModeV1 {
    #[default]
    Off,
    History,
    Retrieval,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedToolEmbeddingV1 {
    pub url: String,
    pub model: String,
}

impl SavedToolEmbeddingV1 {
    pub fn new(url: String, model: String) -> io::Result<Self> {
        // Match the existing embedding owner: never delegate localhost to DNS.
        let url = url
            .strip_prefix("http://localhost")
            .filter(|rest| rest.is_empty() || rest.starts_with([':', '/']))
            .map(|rest| format!("http://127.0.0.1{rest}"))
            .or_else(|| {
                url.strip_prefix("https://localhost")
                    .filter(|rest| rest.is_empty() || rest.starts_with([':', '/']))
                    .map(|rest| format!("https://127.0.0.1{rest}"))
            })
            .unwrap_or(url);
        let saved = Self { url, model };
        saved.validate()?;
        Ok(saved)
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.url.len() > 4096
            || self.url.contains(['@', '?', '#', '\\'])
            || self
                .url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || self.model.trim().is_empty()
            || self.model.len() > 1024
        {
            return Err(invalid("Invalid embedding URL and model pair"));
        }
        let (scheme, rest) = self
            .url
            .split_once("://")
            .ok_or_else(|| invalid("Invalid embedding URL"))?;
        let authority = rest.split('/').next().unwrap_or_default();
        polaris_provider::local::Endpoint::parse(&format!("{scheme}://{authority}"))
            .map_err(|_| invalid("Embeddings require a loopback URL without credentials"))?;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSessionSettingsV1 {
    pub revision: u64,
    pub remember: bool,
    pub tool_memory: ToolMemoryModeV1,
    pub tool_memory_embedding: Option<SavedToolEmbeddingV1>,
    /// Manual compaction thresholds no longer exist. Files written before
    /// that still carry the key: it is read and discarded, and not written back.
    #[serde(
        default,
        rename = "compact_threshold",
        skip_serializing,
        deserialize_with = "discard"
    )]
    _compact_threshold: Discarded,
    pub provider: String,
    pub model: String,
    pub effort: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_bindings: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub role_bindings_active: bool,
}

impl SavedSessionSettingsV1 {
    pub fn new(provider: String, model: String, effort: String) -> io::Result<Self> {
        let saved = Self {
            revision: 0,
            remember: false,
            tool_memory: ToolMemoryModeV1::Off,
            tool_memory_embedding: None,
            _compact_threshold: Discarded,
            provider,
            model,
            effort,
            role_bindings: BTreeMap::new(),
            role_bindings_active: false,
        };
        saved.validate()?;
        Ok(saved)
    }

    pub fn validate(&self) -> io::Result<()> {
        if !valid_binding(&self.provider, &self.model, &self.effort) {
            return Err(invalid("Invalid session settings"));
        }
        if let Some(embedding) = &self.tool_memory_embedding {
            embedding.validate()?;
        }
        if (!self.role_bindings_active && !self.role_bindings.is_empty())
            || self.role_bindings.len() > 32
            || self.role_bindings.iter().any(|(role, tier)| {
                role.is_empty()
                    || role.len() > 128
                    || !role
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                    || !polaris_skills::Tier::ALL
                        .iter()
                        .any(|known| known.name() == tier)
            })
        {
            return Err(invalid(
                "Specify at most 32 role bindings using role names and dwarf|subgiant|giant|supergiant",
            ));
        }
        Ok(())
    }
}

fn valid_binding(provider: &str, model: &str, effort: &str) -> bool {
    !provider.trim().is_empty()
        && provider.len() <= 128
        && !provider.chars().any(char::is_control)
        && !model.trim().is_empty()
        && model.len() <= 1024
        && !model.chars().any(char::is_control)
        && (matches!(effort, "" | "auto") || crate::desktop_store::EFFORTS.contains(&effort))
}

/// Where an OpenAI-compatible provider sends, kept without credentials. The
/// provider and model alone cannot tell a conversation held with a server on
/// this machine from one held with `api.openai.com`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedEndpointV1 {
    /// The provider's own host.
    Default,
    /// The base URL the person pointed it at, as `scheme://host[:port][/path]`.
    Custom(String),
}

/// What `Custom` holds for a base URL that cannot be read. Nothing can be sent
/// to it, so it only has to differ from every endpoint that can.
const UNREADABLE_ENDPOINT: &str = "invalid";

impl SavedEndpointV1 {
    /// The endpoint for the base URL a launch gave the provider; `None` is the
    /// provider's default. User information, query and fragment are dropped, so
    /// a key written into the URL never reaches the conversation file.
    pub fn from_base_url(base_url: Option<&str>) -> Self {
        let Some(base_url) = base_url else {
            return Self::Default;
        };
        let Ok(mut url) = url::Url::parse(base_url) else {
            return Self::Custom(UNREADABLE_ENDPOINT.into());
        };
        // A URL that cannot carry credentials refuses these and has none to drop.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        if url.scheme() == "https"
            && url.host_str() == Some("api.openai.com")
            && url.port_or_known_default() == Some(443)
        {
            return Self::Default;
        }
        Self::Custom(url.as_str().trim_end_matches('/').to_owned())
    }

    fn validate(&self) -> io::Result<()> {
        let Self::Custom(url) = self else {
            return Ok(());
        };
        let credentials = url::Url::parse(url)
            .is_ok_and(|parsed| !parsed.username().is_empty() || parsed.password().is_some());
        if url.is_empty()
            || url.len() > 4096
            || url.chars().any(|c| c.is_whitespace() || c.is_control())
            || url.contains(['?', '#'])
            || credentials
        {
            return Err(invalid("Invalid endpoint"));
        }
        Ok(())
    }
}

/// The provider, model and effort a conversation is held with, and where an
/// OpenAI-compatible provider was reached. Apart from `SavedSessionSettingsV1`:
/// only a confirmed settings command writes that, together with launch flags
/// such as `--remember`, while the host writes this itself whenever the binding
/// it runs on changes, so recording it pins nothing but the binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedBindingV1 {
    pub provider: String,
    pub model: String,
    pub effort: String,
    /// Set for an OpenAI-compatible provider only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<SavedEndpointV1>,
}

impl SavedBindingV1 {
    pub fn new(
        provider: String,
        model: String,
        effort: String,
        endpoint: Option<SavedEndpointV1>,
    ) -> io::Result<Self> {
        let saved = Self {
            provider,
            model,
            effort,
            endpoint,
        };
        saved.validate()?;
        Ok(saved)
    }

    pub fn validate(&self) -> io::Result<()> {
        if !valid_binding(&self.provider, &self.model, &self.effort) {
            return Err(invalid("Invalid conversation binding"));
        }
        if let Some(endpoint) = &self.endpoint {
            endpoint.validate()?;
        }
        Ok(())
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// What a key that is read and thrown away leaves behind: nothing, so two
/// settings never differ by it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Discarded;

fn discard<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Discarded, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| Discarded)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSessionDraftV1 {
    pub revision: u64,
    pub text: String,
}

impl SavedSessionDraftV1 {
    pub fn is_initial(&self) -> bool {
        self.revision == 0 && self.text.is_empty()
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.text.len() > MAX_DRAFT_BYTES || (self.revision == 0 && !self.text.is_empty()) {
            return Err(invalid("Invalid draft storage range"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum SessionSettingsCommandV1 {
    RoleBindings {
        expected_revision: u64,
        bindings: BTreeMap<String, String>,
    },
    Remember {
        enabled: bool,
    },
    ToolMemory {
        mode: ToolMemoryModeV1,
    },
    EmbeddingEndpoint {
        embedding: Option<SavedToolEmbeddingV1>,
    },
    EmbeddingModel {
        embedding: Option<SavedToolEmbeddingV1>,
    },
    Configure {
        expected_revision: u64,
        provider: String,
        model: String,
        effort: String,
    },
    History {
        mode: HistoryMode,
    },
    Draft {
        expected_revision: u64,
        text: String,
    },
    /// The binding the host runs the conversation on. Written without a
    /// confirmation, as a draft is, and it leaves `session_settings` alone.
    Binding {
        binding: SavedBindingV1,
    },
    Goal {
        expected_revision: u64,
        operation: GoalOperationV1,
    },
}

impl SessionSettingsCommandV1 {
    pub fn inventory(&self) -> &'static str {
        match self {
            Self::RoleBindings { .. } => "D13",
            Self::Remember { .. } => "F06",
            Self::ToolMemory { .. } => "F07",
            Self::EmbeddingEndpoint { .. } => "F08",
            Self::EmbeddingModel { .. } => "F09",
            Self::Configure { .. } => "D18",
            Self::History { .. } => "F16",
            // The approved inventory has no row of its own for the binding. It
            // shares the draft's: local to the session, automatic, and it must
            // stay restorable, or every send would make the history before it
            // impossible to rewind across.
            Self::Draft { .. } | Self::Binding { .. } => "D17",
            Self::Goal { .. } => "D20",
        }
    }
}

pub(crate) fn validate_empty_history(snapshot: &ConversationSnapshot) -> io::Result<()> {
    let state = &snapshot.state;
    if snapshot.raw_offset != 0
        || !snapshot.events.is_empty()
        || state.epoch != 0
        || state.raw_commit_offset != 0
        || state.raw_commit_hash != content_hash(&[])
        || !state.recent_turn_ids.is_empty()
        || !state.visible_summary_ids.is_empty()
        || !state.visible_structured_publication_ids.is_empty()
        || state.structured_coverage.is_some()
        || !state.ancestors.is_empty()
        || !state.admission_receipts.is_empty()
    {
        return Err(invalid("Change history mode in a new, empty conversation"));
    }
    Ok(())
}

pub(crate) fn session_only_change(
    before: &ConversationStateV2,
    candidate: &ConversationStateV2,
) -> bool {
    let mut permitted = before.clone();
    permitted.session_settings = candidate.session_settings.clone();
    permitted.draft = candidate.draft.clone();
    permitted.goal = candidate.goal.clone();
    permitted.held_with = candidate.held_with.clone();
    permitted == *candidate
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn advance(revision: u64) -> io::Result<u64> {
    revision
        .checked_add(1)
        .ok_or_else(|| invalid("Saved revision limit reached"))
}

fn cas(expected: u64, actual: u64) -> io::Result<()> {
    if expected != actual {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Saved revision changed",
        ));
    }
    Ok(())
}

fn change_goal(
    previous: Option<&SavedGoal>,
    expected: u64,
    operation: GoalOperationV1,
) -> io::Result<SavedGoal> {
    cas(expected, previous.map_or(0, |goal| goal.revision.get()))?;
    let goal = match operation {
        GoalOperationV1::Set { text } => {
            if text.trim().is_empty() {
                return Err(invalid("The goal cannot be empty"));
            }
            SavedGoal {
                text,
                revision: DecimalU64::new(advance(expected)?),
                active: true,
                stopped: previous.is_some_and(|goal| goal.stopped),
                automatic_used: DecimalU64::new(0),
            }
        }
        operation => {
            let previous = previous.ok_or_else(|| invalid("No saved goal"))?;
            SavedGoal {
                revision: DecimalU64::new(advance(expected)?),
                active: !matches!(operation, GoalOperationV1::Clear) && previous.active,
                stopped: match operation {
                    GoalOperationV1::Stop => true,
                    GoalOperationV1::Resume => false,
                    _ => previous.stopped,
                },
                ..previous.clone()
            }
        }
    };
    goal.validate().map_err(io::Error::other)?;
    Ok(goal)
}

#[cfg(any(unix, windows))]
mod owner;
#[cfg(any(unix, windows))]
pub use owner::{
    PreparedSessionSettingsV1, SessionSettingsError, SessionSettingsOwnerV1,
    SessionSettingsPreviewV1,
};

#[cfg(all(test, unix))]
mod tests;
