//! Shared by the service, the terminal and the line-oriented CLI.
use crate::raster::{MAX_ENCODED_BYTES, MAX_SOURCE_BYTES, image_mime};
use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{fmt, path::PathBuf};

/// Bump when clients can no longer use the server's message or tool contract.
/// Binary versions can be identical across local development builds.
pub const SERVICE_PROTOCOL: u32 = 7;
pub const RESTART_SERVER: &str = "Incompatible xh server. Let tasks finish, save drafts, detach, run xh server stop, then reopen xh";

/// A session is bound to a destination, never to credentials.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub provider: String,
    /// Only an explicit /provider session is allowed to use a non-default connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_from: Option<String>,
    pub endpoint: String,
    pub model: String,
}

/// Only an explicit session choice overrides the profile's bound default.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Model {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    pub id: String,
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl Model {
    pub fn display_label(&self) -> String {
        if self.provider.is_empty() {
            self.id.clone()
        } else {
            format!("[{}] {}", self.provider, self.id)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ToolMode {
    #[value(hide = true)]
    Off,
    #[default]
    Read,
    #[serde(alias = "write")]
    #[value(alias = "write")]
    Edit,
    Full,
}

impl ToolMode {
    pub const CHOICES: [Self; 3] = [Self::Read, Self::Edit, Self::Full];

    pub fn parse_label(text: &str) -> Option<Self> {
        Self::CHOICES
            .into_iter()
            .find(|mode| mode.label().eq_ignore_ascii_case(text))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Full => "full",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub root: PathBuf,
    pub mode: ToolMode,
    device: u64,
    inode: u64,
}

impl Workspace {
    pub fn current(mode: ToolMode) -> Result<Option<Self>> {
        if mode == ToolMode::Off {
            return Ok(None);
        }
        Self::at(std::env::current_dir()?.canonicalize()?, mode).map(Some)
    }

    pub fn at(root: PathBuf, mode: ToolMode) -> Result<Self> {
        #[cfg(unix)]
        let (device, inode) = {
            let meta = root.metadata()?;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let (device, inode) = crate::winfs::id(&crate::winfs::open_dir(&root)?)?;
        let workspace = Self {
            root,
            mode,
            device,
            inode,
        };
        workspace.verify()?;
        Ok(workspace)
    }

    pub fn verify(&self) -> Result<()> {
        self.open_root().map(drop)
    }

    pub fn open_root(&self) -> Result<std::fs::File> {
        #[cfg(unix)]
        use rustix::fs::{Mode, OFlags, open};
        ensure!(
            self.mode != ToolMode::Off
                && self.root.is_absolute()
                && self.root.parent().is_some()
                && self.root.to_str().is_some(),
            "choose a project directory or disable tools"
        );
        #[cfg(windows)]
        let directory = crate::winfs::open_dir(&self.root)?;
        #[cfg(unix)]
        let directory = std::fs::File::from(
            open(
                &self.root,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .context("workspace unavailable")?,
        );
        #[cfg(unix)]
        let id = {
            let meta = directory.metadata()?;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let id = crate::winfs::id(&directory)?;
        // A remounted Btrfs subvolume can have a different device number.
        #[cfg(unix)]
        let same_directory = id.1 == self.inode;
        #[cfg(windows)]
        let same_directory = id == (self.device, self.inode);
        ensure!(
            self.root.canonicalize()? == self.root && same_directory,
            "workspace moved or replaced, start a new session"
        );
        Ok(directory)
    }
}

pub const DEFAULT_TITLE: &str = "New session";
pub const MAX_PROMPT_BYTES: usize = 256 * 1024;
// Large enough to always include the running turn and the entire queue.
pub const MAX_TURNS: usize = 64;
/// Keep the metadata attached to live progress bounded even for years-old sessions.
pub const MAX_COMPACTION_MARKERS: usize = 256;

/// A validated image payload. Debug output is redacted so base64 never reaches logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageData {
    pub mime: String,
    pub data: String,
}

impl fmt::Debug for ImageData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageData")
            .field("mime", &self.mime)
            .field("bytes", &self.byte_len())
            .finish()
    }
}

impl ImageData {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::with_preview(bytes).map(|(image, _)| image)
    }

    pub fn with_preview(bytes: &[u8]) -> Result<(Self, Option<crate::raster::Raster>)> {
        let (bytes, preview) = crate::raster::prepare_preview(bytes)?;
        let mime = image_mime(&bytes).context("unsupported image format")?;
        Ok((Self::from_parts(mime.into(), &bytes), preview))
    }

    pub fn from_parts(mime: String, bytes: &[u8]) -> Self {
        Self {
            mime,
            data: BASE64_STANDARD.encode(bytes),
        }
    }

    pub fn from_data_url(text: &str) -> Result<Self> {
        Self::url_with_preview(text).map(|(image, _)| image)
    }

    pub fn url_with_preview(text: &str) -> Result<(Self, Option<crate::raster::Raster>)> {
        let (_, rest) = text
            .trim()
            .split_at_checked(5)
            .filter(|(prefix, _)| prefix.eq_ignore_ascii_case("data:"))
            .context("invalid image data URL")?;
        let (meta, data) = rest.split_once(',').context("invalid image data URL")?;
        let (mime, encoding) = meta.split_once(';').unwrap_or((meta, ""));
        ensure!(
            encoding.eq_ignore_ascii_case("base64"),
            "invalid image data URL"
        );
        let max = MAX_SOURCE_BYTES.div_ceil(3) * 4;
        ensure!(data.len() <= max + max / 16, "Image exceeds 64 MiB");
        let clean;
        let data = if data.bytes().any(|b| b.is_ascii_whitespace()) {
            clean = data
                .chars()
                .filter(|c| !c.is_ascii_whitespace())
                .collect::<String>();
            clean.as_str()
        } else {
            data
        };
        ensure!(data.len() <= max, "Image exceeds 64 MiB");
        let bytes = BASE64_STANDARD
            .decode(data)
            .context("invalid image data URL")?;
        let detected = image_mime(&bytes).context("unsupported image format")?;
        ensure!(
            mime_matches(mime.trim(), detected),
            "invalid image data URL"
        );
        Self::with_preview(&bytes)
    }

    pub fn decode(&self) -> Result<(String, Vec<u8>)> {
        ensure!(
            self.data.len() <= MAX_ENCODED_BYTES,
            "Encoded image exceeds 5 MiB"
        );
        let bytes = BASE64_STANDARD
            .decode(&self.data)
            .context("invalid image data")?;
        let detected = image_mime(&bytes).context("unsupported image format")?;
        ensure!(mime_matches(&self.mime, detected), "image type mismatch");
        crate::raster::check_prepared(&bytes)?;
        Ok((detected.into(), bytes))
    }

    pub fn byte_len(&self) -> usize {
        let padding = self
            .data
            .bytes()
            .rev()
            .take_while(|&b| b == b'=')
            .count()
            .min(2);
        (self.data.len() / 4 * 3).saturating_sub(padding)
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data)
    }
}

fn mime_matches(declared: &str, detected: &str) -> bool {
    declared.eq_ignore_ascii_case(detected)
        || (detected == "image/jpeg" && declared.eq_ignore_ascii_case("image/jpg"))
}

pub const MAX_IMAGES: usize = 8;

pub fn image_label(index: usize) -> String {
    format!("[Image #{}]", index + 1)
}

pub fn strip_leading_image_labels(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("[Image #")
            && let Some(end) = rest.find(']')
            && end > 0
            && rest[..end].bytes().all(|b| b.is_ascii_digit())
        {
            s = &rest[end + 1..];
            continue;
        }
        return s;
    }
}

pub fn validate_prompt_with_images(prompt: &str, count: usize) -> Result<String> {
    ensure!(count <= MAX_IMAGES, "Too many images (limit {MAX_IMAGES})");
    if count == 0 {
        validate_prompt(prompt)?;
        return Ok(prompt.to_owned());
    }
    // Clients that send unlabelled text get the canonical prefix. Inline labels
    // reference the same numbered array regardless of their cursor position.
    let full = if prompt.contains("[Image #") {
        ensure!(
            (0..count).all(|i| prompt.matches(&image_label(i)).count() == 1),
            "Missing or duplicate image placeholder"
        );
        prompt.to_owned()
    } else {
        let labels = (0..count).map(image_label).collect::<Vec<_>>().join(" ");
        if prompt.is_empty() {
            labels
        } else {
            format!("{labels} {prompt}")
        }
    };
    validate_prompt(&full)?;
    Ok(full)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Completed,
    Cancelled,
    Interrupted,
}

impl Status {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Interrupted)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        })
    }
}

// Bound retained progress, never the amount of work an agent can perform.
const MAX_COMPLETED_STEPS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOp {
    Status,
    Stop(String),
    Close(String),
    Approve { name: String, id: String },
    Deny { name: String, id: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportPolicy {
    #[default]
    Final,
    EveryTurn,
    Never,
}

/// Ordered by strictness. A project profile may require more confirmation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    #[default]
    Auto,
    Parent,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentApproval {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub user_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    /// Stable across work requests and archival, distinct after name reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// Original display name for a closed, read-only worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    pub profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub report: ReportPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<AgentApproval>,
    pub running: bool,
    pub queued: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<AgentProgress>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    #[default]
    CallingModel,
    WaitingForReply,
    WaitingForApproval,
    RunningTool,
    Completed,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentToolProgress {
    pub name: String,
    pub status: ToolStatus,
}

/// Bounded probe for the current or last task. Never carries model thinking,
/// tool arguments, paths, result bodies or assistant text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentProgress {
    pub phase: AgentPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub tools_started: usize,
    pub tools_finished: usize,
    pub tools_failed: usize,
    pub current_tool: Option<AgentToolProgress>,
    pub last_tool: Option<AgentToolProgress>,
    pub output_bytes: usize,
    pub model_requests: usize,
    pub context_tokens: Option<u64>,
    pub last_activity_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_output_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
    Stopped,
}

/// Byte position within the assistant text and stream revision break ties
/// between calls and ephemeral details without saving the details themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Anchor {
    pub offset: usize,
    pub seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStep {
    Delegate,
    Worker(String),
}

/// Raw tool inputs and results are not saved with a step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentStep>,
    #[serde(default)]
    pub at: Anchor,
    pub index: usize,
    pub name: String,
    pub status: ToolStatus,
}

impl ToolStep {
    // Sessions created before worker views stored internal steps on the parent.
    pub fn is_worker(&self) -> bool {
        matches!(self.agent, Some(AgentStep::Worker(_)))
            || self.name.split_once('/').is_some_and(|(prefix, _)| {
                prefix
                    .strip_prefix("agent")
                    .is_some_and(|n| n.parse::<usize>().is_ok())
            })
    }
    pub fn apply(&self, steps: &mut Vec<Self>) -> Result<()> {
        ensure!(
            self.name.len() <= 96
                && !self.name.is_empty()
                && self
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/')),
            "invalid tool step"
        );
        if let Some(AgentStep::Worker(name)) = &self.agent {
            validate_id(name)?;
        }
        if self.status == ToolStatus::Running {
            ensure!(
                self.index == steps.last().map_or(0, |s| s.index + 1),
                "out-of-order tool start"
            );
            if steps.len() >= MAX_COMPLETED_STEPS
                && let Some(done) = steps.iter().position(|s| s.status != ToolStatus::Running)
            {
                steps.remove(done);
            }
            steps.push(self.clone());
        } else {
            let prior = steps
                .iter_mut()
                .find(|s| s.index == self.index)
                .context("missing tool start")?;
            ensure!(
                prior.name == self.name
                    && prior.agent == self.agent
                    && prior.status == ToolStatus::Running,
                "invalid tool completion"
            );
            prior.status = self.status;
        }
        Ok(())
    }
}

impl fmt::Display for ToolStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = match self.status {
            ToolStatus::Running => "running",
            ToolStatus::Done => "done",
            ToolStatus::Failed => "failed",
            ToolStatus::Stopped => "stopped",
        };
        match &self.agent {
            Some(AgentStep::Delegate) => write!(f, "delegate · {status}"),
            Some(AgentStep::Worker(name)) => write!(f, "{} · {status}  ·  @{name}", self.name),
            None => write!(f, "{} · {status}", self.name),
        }
    }
}

/// A projection of an immutable historical turn, reconstructed from its
/// branch cursor. This metadata never contains a tool input or result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Before(Anchor),
    Through(Anchor),
}

/// An additional user message accepted at a model/tool boundary. The parent
/// output remains byte-for-byte model text; offsets preserve its chronology.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guidance {
    pub id: String,
    pub prompt: String,
    pub at: Anchor,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance: Vec<Guidance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip)]
    pub boundary: Option<Boundary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats: Option<Box<crate::metrics::Stats>>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub prompt: String,
    pub output: String,
    pub status: Status,
    #[serde(default, skip_serializing_if = "is_false")]
    pub steering: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Turn {
    pub fn transcript(&self) -> String {
        let mut text = String::new();
        let mut start = 0;
        for input in &self.guidance {
            if let Some(part) = self.output.get(start..input.at.offset) {
                text.push_str(part);
                text.push_str("\n> ");
                text.push_str(&input.prompt);
                text.push('\n');
                start = input.at.offset;
            }
        }
        text.push_str(&self.output[start..]);
        text
    }
    pub fn visible_tools(&self) -> impl Iterator<Item = &ToolStep> {
        self.tools.iter().filter(|step| !step.is_worker())
    }
    pub fn close_tools(&mut self) {
        if self.status.is_finished() {
            for step in &mut self.tools {
                if step.status == ToolStatus::Running {
                    step.status = ToolStatus::Stopped;
                }
            }
        }
    }
    pub fn outcome(&self) -> String {
        format_outcome(self.status, self.error.as_deref())
    }
}

pub fn format_outcome(status: Status, error: Option<&str>) -> String {
    match error {
        Some(reason) => format!("{status} · {}", safe_text(reason)),
        None => status.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    pub id: String,
    pub title: String,
    pub seq: u64,
    pub running: Option<String>,
    pub queued: usize,
    pub connected: usize,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    #[default]
    Idle,
    Preparing,
    Summarizing,
    Saving,
    Completed,
    Failed,
    Cancelled,
}

impl CompactionPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Preparing => "Preparing",
            Self::Summarizing => "Summarizing",
            Self::Saving => "Saving",
            Self::Completed => "Complete",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompactionKind {
    Manual,
    Auto,
    Rolling,
    Legacy,
}

/// Timeline metadata only. Fetch summary text separately on expansion.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionMarker {
    pub id: String,
    pub turn: String,
    pub kind: CompactionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covered_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_tokens: Option<u64>,
}

/// Live progress and persisted markers on the current branch.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactionState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<CompactionMarker>,
    /// The post-compaction estimate only applies at the indicated turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub phase: CompactionPhase,
    #[serde(default)]
    pub percent: u8,
    #[serde(default)]
    pub automatic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl CompactionState {
    pub fn idle() -> Self {
        Self::default()
    }

    pub fn is_idle(&self) -> bool {
        self.phase == CompactionPhase::Idle
            && self.after_tokens.is_none()
            && self.markers.is_empty()
    }
    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            CompactionPhase::Preparing | CompactionPhase::Summarizing | CompactionPhase::Saving
        )
    }
}

/// Volatile retry progress shared by every terminal attached to the session.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetryState {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay_ms: u64,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<Choice>,
    pub id: String,
    pub title: String,
    pub seq: u64,
    pub turns: Vec<Turn>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    #[serde(flatten)]
    pub change: Change,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    ToolsChanged {
        workspace: Workspace,
    },
    Selected {
        choice: Choice,
    },
    Queued {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_requests: Option<u32>,
        #[serde(default, skip_serializing_if = "is_false")]
        steering: bool,
    },
    Guided {
        id: String,
        input: Guidance,
    },
    Withdrawn {
        id: String,
        operation: String,
    },
    Started {
        id: String,
    },
    Usage {
        id: String,
        context_tokens: Option<u64>,
    },
    Delta {
        id: String,
        text: String,
    },
    Tool {
        id: String,
        step: ToolStep,
    },
    Finished {
        id: String,
        status: Status,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stats: Option<Box<crate::metrics::Stats>>,
    },
}

impl Snapshot {
    pub fn running(&self) -> Option<&Turn> {
        self.turns.iter().find(|t| t.status == Status::Running)
    }

    fn turn_mut(&mut self, id: &str) -> Result<&mut Turn> {
        self.turns
            .iter_mut()
            .find(|t| t.id == id)
            .context("unknown turn")
    }

    pub fn apply(&mut self, event: &Event) -> Result<()> {
        ensure!(
            self.seq.checked_add(1) == Some(event.seq),
            "event gap after {}",
            self.seq
        );
        match &event.change {
            // A workspace belongs to the session binding, outside the turn snapshot.
            Change::ToolsChanged { .. } => (),
            Change::Selected { choice } => self.choice = Some(choice.clone()),
            Change::Queued {
                id,
                agent,
                prompt,
                max_requests,
                steering,
            } => {
                ensure!(!self.turns.iter().any(|t| &t.id == id), "duplicate turn");
                if self.turns.len() == MAX_TURNS {
                    ensure!(self.turns[0].status.is_finished(), "session window full");
                    self.turns.remove(0);
                }
                self.turns.push(Turn {
                    guidance: Vec::new(),
                    context_tokens: None,
                    boundary: None,
                    choice: self.choice.clone(),
                    max_requests: *max_requests,
                    stats: None,
                    id: id.clone(),
                    agent: agent.clone(),
                    prompt: prompt.clone(),
                    output: String::new(),
                    status: Status::Queued,
                    steering: *steering,
                    tools: Vec::new(),
                    error: None,
                });
            }
            Change::Guided { id, input } => {
                ensure!(
                    self.running()
                        .is_some_and(|t| t.id == *id && t.output.len() == input.at.offset),
                    "invalid guidance position"
                );
                let pos = self
                    .turns
                    .iter()
                    .position(|t| {
                        t.id == input.id && t.status == Status::Queued && t.prompt == input.prompt
                    })
                    .context("missing queued input")?;
                self.turns.remove(pos);
                self.turn_mut(id)?.guidance.push(input.clone());
            }
            Change::Withdrawn { id, .. } => {
                let pos = self
                    .turns
                    .iter()
                    .position(|t| t.id == *id && t.status == Status::Queued)
                    .context("Message is no longer queued")?;
                self.turns.remove(pos);
            }
            Change::Started { id } => {
                ensure!(self.running().is_none(), "a turn is already running");
                let first = self
                    .turns
                    .iter_mut()
                    .find(|t| t.status == Status::Queued)
                    .context("no queued turn")?;
                ensure!(&first.id == id, "turn is out of order");
                first.status = Status::Running;
                first.steering = false;
            }
            Change::Usage { id, context_tokens } => {
                let turn = self.turn_mut(id)?;
                ensure!(turn.status == Status::Running, "usage for inactive turn");
                turn.context_tokens = *context_tokens;
            }
            Change::Delta { id, text } => {
                let turn = self.turn_mut(id)?;
                ensure!(turn.status == Status::Running, "output for inactive turn");
                turn.output.push_str(text);
            }
            Change::Tool { id, step } => {
                let turn = self.turn_mut(id)?;
                ensure!(turn.status == Status::Running, "tool for inactive turn");
                step.apply(&mut turn.tools)?;
            }
            Change::Finished {
                id,
                status,
                error,
                stats,
            } => {
                let turn = self.turn_mut(id)?;
                ensure!(
                    status.is_finished()
                        && (turn.status == Status::Running
                            || (turn.status == Status::Queued && *status == Status::Cancelled)),
                    "invalid completion"
                );
                let was_running = turn.status == Status::Running;
                turn.status = *status;
                turn.steering = false;
                turn.close_tools();
                turn.error.clone_from(error);
                turn.stats.clone_from(stats);
                if was_running {
                    for pending in &mut self.turns {
                        if pending.status == Status::Queued {
                            pending.steering = false;
                        }
                    }
                }
            }
        }
        self.seq = event.seq;
        Ok(())
    }
}

/// An interactive client creates and subscribes in one operation. Scripted
/// reservations use the same settings but have no initial viewer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewSession {
    pub session: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// Project identity without granting tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<Choice>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Export {
        session: String,
    },
    Import {
        init: NewSession,
        data: serde_json::Value,
    },
    Tree {
        session: String,
    },
    Navigate {
        session: String,
        seq: u64,
        target: String,
    },
    Observe {
        session: String,
        name: String,
    },
    Agents {
        session: String,
        action: AgentOp,
    },
    SetTools {
        session: String,
        route: Route,
        seq: u64,
        mode: ToolMode,
    },
    Select {
        session: String,
        route: Route,
        choice: Choice,
    },
    Status,
    Usage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    RefreshModels,
    Reload {
        session: String,
    },
    Stop,
    Create(NewSession),
    Start(NewSession),
    List,
    Browse,
    Delete {
        session: String,
        seq: u64,
    },
    History {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        before: Option<String>,
    },
    Details {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        turns: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<crate::detail::Kind>,
    },
    CompactionSummary {
        session: String,
        id: String,
    },
    Get {
        session: String,
        id: String,
    },
    Steer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<Route>,
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        id: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
    },
    Submit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<Route>,
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        id: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_requests: Option<u32>,
    },
    Withdraw {
        session: String,
        id: String,
        operation: String,
    },
    Cancel {
        session: String,
        id: String,
    },
    Compact {
        session: String,
    },
    CancelCompaction {
        session: String,
    },
    Watch {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        interactive: bool,
        session: String,
        after: Option<u64>,
    },
    Web {
        action: String,
        id: Option<String>,
    },
    Auth {
        action: crate::auth::AuthOp,
    },
    Draft {
        session: String,
        text: Option<String>,
    },
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "IDs must contain 1 to 64 ASCII letters, digits, '-' or '_'"
    );
    Ok(())
}

pub fn validate_prompt(prompt: &str) -> Result<()> {
    ensure!(!prompt.trim().is_empty(), "prompt cannot be empty");
    ensure!(
        prompt.len() <= MAX_PROMPT_BYTES,
        "prompt exceeds {MAX_PROMPT_BYTES} bytes"
    );
    Ok(())
}

impl Request {
    /// Only these requests can establish the private shell environment. The
    /// service also checks the stored mode for submissions to existing sessions.
    pub fn shell_session(&self) -> Option<&str> {
        match self {
            Self::Start(init) | Self::Create(init) | Self::Import { init, .. }
                if init
                    .workspace
                    .as_ref()
                    .is_some_and(|ws| ws.mode == ToolMode::Full) =>
            {
                Some(&init.session)
            }
            Self::SetTools {
                session,
                mode: ToolMode::Full,
                ..
            }
            | Self::Submit { session, .. }
            | Self::Steer { session, .. } => Some(session),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Status | Self::RefreshModels | Self::Stop | Self::List | Self::Browse => Ok(()),
            Self::Usage { provider } => {
                if let Some(p) = provider {
                    validate_id(p)?;
                }
                Ok(())
            }
            Self::Export { session } => validate_id(session),
            Self::Create(start) | Self::Start(start) | Self::Import { init: start, .. } => {
                let NewSession {
                    directory,
                    session,
                    title,
                    workspace,
                    route,
                    choice,
                } = start;
                ensure!(
                    choice.is_none() || (route.is_some() && matches!(self, Self::Start(_))),
                    "unexpected initial model selection"
                );
                if let Some(dir) = directory {
                    ensure!(
                        workspace.is_none() && dir.is_absolute(),
                        "expected an absolute session directory without tools"
                    );
                }
                if let Some(ws) = workspace {
                    ensure!(route.is_some(), "tools require a model provider");
                    ws.verify()?;
                }
                ensure!(
                    !title.trim().is_empty()
                        && title.len() <= 256
                        && !title.chars().any(char::is_control),
                    "title must be one line of 1 to 256 bytes"
                );
                validate_id(session)
            }
            Self::History {
                session,
                agent,
                before,
            } => {
                if let Some(agent) = agent {
                    validate_id(agent)?;
                }
                if let Some(cursor) = before {
                    validate_id(cursor)?;
                }
                validate_id(session)
            }
            Self::Details {
                session,
                agent,
                turns,
                focus: _,
            } => {
                ensure!(
                    (1..=MAX_TURNS).contains(&turns.len()),
                    "details require 1 to {MAX_TURNS} turns"
                );
                validate_id(session)?;
                if let Some(agent) = agent {
                    validate_id(agent)?;
                }
                for turn in turns {
                    validate_id(turn)?;
                }
                Ok(())
            }
            Self::Observe { session, name } => {
                validate_id(name)?;
                validate_id(session)
            }
            Self::Web { action, id } => {
                ensure!(
                    matches!(
                        action.as_str(),
                        "status" | "start" | "stop" | "pair" | "pair_view" | "devices" | "revoke"
                    ),
                    "unknown web action"
                );
                if action == "revoke" {
                    validate_id(id.as_deref().context("revoke requires a device id")?)?;
                } else {
                    ensure!(id.is_none(), "{action} does not accept a device id");
                }
                Ok(())
            }
            Self::Auth { action } => action.validate(),
            Self::Delete { session, .. }
            | Self::Draft { session, .. }
            | Self::Tree { session }
            | Self::Navigate { session, .. }
            | Self::Agents { session, .. }
            | Self::Watch { session, .. }
            | Self::SetTools { session, .. }
            | Self::Select { session, .. }
            | Self::Reload { session }
            | Self::Compact { session }
            | Self::CancelCompaction { session } => validate_id(session),
            Self::Withdraw {
                session,
                id,
                operation,
            } => {
                validate_id(session)?;
                validate_id(id)?;
                validate_id(operation)
            }
            Self::Get { session, id }
            | Self::Cancel { session, id }
            | Self::CompactionSummary { session, id } => {
                validate_id(session)?;
                validate_id(id)
            }
            Self::Steer {
                session,
                agent,
                id,
                prompt,
                images,
                ..
            } => {
                if let Some(agent) = agent {
                    validate_id(agent)?;
                    ensure!(images.is_empty(), "Images are not supported in agent view");
                }
                validate_prompt_with_images(prompt, images.len())?;
                ensure!(
                    images.iter().all(|i| i.data.len() <= MAX_ENCODED_BYTES),
                    "Encoded image exceeds 5 MiB"
                );
                validate_id(session)?;
                validate_id(id)
            }
            Self::Submit {
                session,
                agent,
                id,
                prompt,
                images,
                max_requests,
                ..
            } => {
                if let Some(agent) = agent {
                    validate_id(agent)?;
                    ensure!(images.is_empty(), "Images are not supported in agent view");
                }
                validate_prompt_with_images(prompt, images.len())?;
                ensure!(*max_requests != Some(0), "max_requests must be positive");
                ensure!(
                    images.iter().all(|i| i.data.len() <= MAX_ENCODED_BYTES),
                    "Encoded image exceeds 5 MiB"
                );
                validate_id(session)?;
                validate_id(id)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub parent: Option<String>,
    pub kind: String,
    pub label: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Exported {
        data: serde_json::Value,
    },
    /// Private, pre-admission handshake on the requesting client's socket only.
    ShellEnvironment,
    ModelsRefreshed,
    Reloaded,
    ToolsSet {
        workspace: Workspace,
    },
    Accepted {
        id: String,
    },
    Tree {
        seq: u64,
        nodes: Vec<Node>,
        active: Option<String>,
    },
    Navigated {
        draft: Option<String>,
    },
    Preview {
        snapshot: Snapshot,
        rows: Vec<crate::detail::Detail>,
    },
    Agents {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        parent_waiting: bool,
        agents: Vec<AgentInfo>,
    },
    CompactionSummary {
        session: String,
        id: String,
        summary: String,
    },
    Details {
        session: String,
        reset: bool,
        rows: Vec<crate::detail::Detail>,
    },
    Selected {
        choice: Choice,
    },
    Web {
        data: serde_json::Value,
    },
    Auth {
        data: crate::auth::AuthReply,
    },
    Usage {
        report: crate::usage::UsageReport,
    },
    Drafts {
        data: serde_json::Value,
    },
    Server {
        #[serde(skip_serializing_if = "Option::is_none")]
        protocol: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        running: bool,
        pid: Option<u32>,
        connected: usize,
        busy: usize,
    },
    Created {
        session: String,
    },
    Withdrawn {
        id: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
    },
    Deleted {
        session: String,
    },
    Sessions {
        sessions: Vec<Summary>,
    },
    History {
        session: String,
        turns: Vec<Turn>,
    },
    Turn {
        session: String,
        turn: Turn,
    },
    Snapshot {
        session: Snapshot,
    },
    Compaction {
        session: String,
        state: CompactionState,
    },
    Retry {
        session: String,
        state: Option<RetryState>,
    },
    Event {
        session: String,
        event: Event,
    },
    Ready {
        protocol: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        providers: Vec<String>,
        #[serde(default)]
        steering: bool,
        #[serde(default)]
        views: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<Model>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directory: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<Workspace>,
        #[serde(default, skip_serializing_if = "CompactionState::is_idle")]
        compaction: CompactionState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_started_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        session: String,
        seq: u64,
        connected: usize,
    },
    Presence {
        session: String,
        connected: usize,
    },
    Closing,
    Error {
        message: String,
    },
}

impl Reply {
    pub fn stopped() -> Self {
        Self::Server {
            protocol: None,
            model: None,
            running: false,
            pid: None,
            connected: 0,
            busy: 0,
        }
    }
}

/// Preserve data on the wire. Never write user or model escape sequences to a terminal.
pub fn safe_text(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn workspace_accepts_device_change_but_rejects_replacement() {
        use std::fs;

        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("xh-workspace-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let root = dir.join("root");
        fs::create_dir(&root).unwrap();
        let mut workspace = Workspace::at(root.clone(), ToolMode::Full).unwrap();
        let device = workspace.device;
        workspace.device = device.wrapping_add(1);
        workspace.verify().unwrap();

        workspace.device = device;
        fs::rename(&root, dir.join("previous")).unwrap();
        fs::create_dir(&root).unwrap();
        let result = workspace.verify();
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "workspace moved or replaced, start a new session"
        );
    }

    #[test]
    fn invalid_transitions_leave_snapshot_unchanged() {
        let mut model = Snapshot {
            choice: None,
            id: "s".into(),
            title: "test".into(),
            seq: 0,
            turns: vec![],
        };
        let first = Event {
            seq: 1,
            change: Change::Queued {
                id: "a".into(),
                agent: None,
                prompt: "你好".into(),
                max_requests: None,
                steering: false,
            },
        };
        model.apply(&first).unwrap();
        let expected = model.clone();
        assert!(model.apply(&first).is_err());
        assert!(
            model
                .apply(&Event {
                    seq: 3,
                    change: Change::Started { id: "a".into() }
                })
                .is_err()
        );
        assert!(
            model
                .apply(&Event {
                    seq: 2,
                    change: Change::Delta {
                        id: "a".into(),
                        text: "early".into()
                    }
                })
                .is_err()
        );
        assert_eq!(model, expected);
    }

    #[test]
    fn display_replaces_terminal_controls() {
        assert_eq!(
            safe_text("a\x1b[2J\r\u{9b}\n中"),
            "a\u{fffd}[2J\u{fffd}\u{fffd}\n中"
        );
    }
    #[test]
    fn tools_default_to_read_and_old_write_workspaces_restore_as_edit() {
        assert_eq!(ToolMode::default(), ToolMode::Read);
        let stored = r#"{"root":"/tmp/project","mode":"write","device":1,"inode":2}"#;
        let ws: Workspace = serde_json::from_str(stored).unwrap();
        assert_eq!(ws.mode, ToolMode::Edit);
        assert_eq!(ws.mode.label(), "edit");
        assert_eq!(serde_json::to_value(ws).unwrap()["mode"], "edit");
    }

    #[test]
    fn stored_write_tool_steps_keep_their_historical_name() {
        let step: ToolStep =
            serde_json::from_str(r#"{"index":0,"name":"write","status":"done"}"#).unwrap();
        assert_eq!(step.name, "write");
        assert_eq!(serde_json::to_value(&step).unwrap()["name"], "write");
    }

    #[test]
    fn image_data_validates_and_redacts_wire_payloads() {
        let png = &crate::raster::test_png();
        let image = ImageData::from_bytes(png).unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.byte_len(), png.len());
        let url = image.data_url();
        assert_eq!(url, format!("data:image/png;base64,{}", image.data));
        assert_eq!(ImageData::from_data_url(&url).unwrap(), image);
        assert!(!format!("{image:?}").contains(&image.data));
        assert!(ImageData::from_bytes(b"plain").is_err());
        assert!(ImageData::from_data_url("data:image/jpeg;base64,AAAA").is_err());
        assert!(ImageData::from_data_url("data:image/png;base64,bm90").is_err());
        let request = Request::Submit {
            route: None,
            session: "s".into(),
            agent: None,
            id: "t".into(),
            prompt: "look".into(),
            images: vec![image],
            max_requests: None,
        };
        request.validate().unwrap();
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["images"].as_array().unwrap().len(), 1);
        assert!(json.get("max_requests").is_none());
        let text_only = Request::Submit {
            route: None,
            session: "s".into(),
            agent: None,
            id: "t".into(),
            prompt: "look".into(),
            images: vec![],
            max_requests: None,
        };
        assert!(
            serde_json::to_value(&text_only)
                .unwrap()
                .get("images")
                .is_none()
        );
    }

    #[test]
    fn image_placeholders_are_inline_and_unambiguous() {
        assert_eq!(
            validate_prompt_with_images("", 2).unwrap(),
            "[Image #1] [Image #2]"
        );
        assert_eq!(
            validate_prompt_with_images("hi", 1).unwrap(),
            "[Image #1] hi"
        );
        let inline = "左[Image #2]中[Image #1]右";
        assert_eq!(validate_prompt_with_images(inline, 2).unwrap(), inline);
        assert!(validate_prompt_with_images("[Image #1][Image #1]", 1).is_err());
        assert!(validate_prompt_with_images("x", MAX_IMAGES + 1).is_err());
        assert_eq!(validate_prompt_with_images("", 1).unwrap(), "[Image #1]");
        assert!(validate_prompt_with_images("", 0).is_err());
        let huge = format!("[Image #1] {}", "x".repeat(MAX_PROMPT_BYTES));
        assert!(validate_prompt_with_images(&huge, 1).is_err());
    }

    #[test]
    fn steer_request_validates_images_and_strips_leading_labels() {
        let png = &crate::raster::test_png();
        let image = ImageData::from_bytes(png).unwrap();
        let empty_prompt = Request::Steer {
            route: None,
            session: "s".into(),
            agent: None,
            id: "g1".into(),
            prompt: String::new(),
            images: vec![image.clone()],
        };
        empty_prompt.validate().unwrap();
        assert_eq!(validate_prompt_with_images("", 1).unwrap(), "[Image #1]");

        let mut oversize = image;
        oversize.data = "A".repeat(MAX_ENCODED_BYTES + 1);
        let too_big = Request::Steer {
            route: None,
            session: "s".into(),
            agent: None,
            id: "g2".into(),
            prompt: "look".into(),
            images: vec![oversize],
        };
        assert!(too_big.validate().is_err());

        assert_eq!(
            strip_leading_image_labels("[Image #1]/skill demo"),
            "/skill demo"
        );
        assert_eq!(
            strip_leading_image_labels("[Image #1] [Image #2]  /agent a b"),
            "/agent a b"
        );
        assert_eq!(strip_leading_image_labels("  [Image #12]"), "");
        assert_eq!(
            strip_leading_image_labels("[Image #] /skill"),
            "[Image #] /skill"
        );
    }

    #[test]
    fn model_context_window_is_optional_on_the_wire() {
        let plain: Model = serde_json::from_str(r#"{"id":"m","efforts":[]}"#).unwrap();
        assert_eq!(plain.context_window, None);
        let with_window = Model {
            provider: "google".into(),
            id: "m".into(),
            efforts: vec![],
            context_window: Some(131072),
        };
        assert_eq!(with_window.display_label(), "[google] m");
        assert_eq!(
            serde_json::to_value(&with_window).unwrap()["context_window"],
            131072
        );
        let without_window = Model {
            provider: String::new(),
            id: "m".into(),
            efforts: vec![],
            context_window: None,
        };
        assert_eq!(without_window.display_label(), "m");
        assert!(
            serde_json::to_value(&without_window)
                .unwrap()
                .get("context_window")
                .is_none()
        );
    }

    #[test]
    fn submit_request_max_requests_is_optional_and_rejects_zero() {
        let omitted: Request =
            serde_json::from_str(r#"{"op":"submit","session":"s","id":"t","prompt":"hi"}"#)
                .unwrap();
        assert!(matches!(
            omitted,
            Request::Submit {
                max_requests: None,
                ..
            }
        ));
        omitted.validate().unwrap();
        assert!(
            serde_json::to_value(&omitted)
                .unwrap()
                .get("max_requests")
                .is_none()
        );
        let zero: Request = serde_json::from_str(
            r#"{"op":"submit","session":"s","id":"t","prompt":"hi","max_requests":0}"#,
        )
        .unwrap();
        assert!(zero.validate().is_err());
        let bounded = Request::Submit {
            route: None,
            session: "s".into(),
            agent: None,
            id: "t".into(),
            prompt: "hi".into(),
            images: vec![],
            max_requests: Some(3),
        };
        bounded.validate().unwrap();
        assert_eq!(serde_json::to_value(&bounded).unwrap()["max_requests"], 3);
    }

    #[test]
    fn turns_and_events_carry_optional_budget_and_stats() {
        let stats = Box::new(crate::metrics::Stats::default());
        let old: Turn =
            serde_json::from_str(r#"{"id":"a","prompt":"hi","output":"","status":"completed"}"#)
                .unwrap();
        assert_eq!(old.max_requests, None);
        assert!(old.stats.is_none());
        let plain = serde_json::to_value(&old).unwrap();
        assert!(plain.get("max_requests").is_none());
        assert!(plain.get("stats").is_none());
        let bounded = Turn {
            max_requests: Some(2),
            stats: Some(stats.clone()),
            ..old
        };
        let value = serde_json::to_value(&bounded).unwrap();
        assert_eq!(value["max_requests"], 2);
        assert!(value.get("stats").is_some());
        let round_trip: Turn = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, bounded);

        let queued: Change =
            serde_json::from_str(r#"{"kind":"queued","id":"a","prompt":"hi"}"#).unwrap();
        assert!(matches!(
            queued,
            Change::Queued {
                max_requests: None,
                ..
            }
        ));
        assert!(
            serde_json::to_value(&queued)
                .unwrap()
                .get("max_requests")
                .is_none()
        );
        let with_budget = Change::Queued {
            id: "a".into(),
            agent: None,
            prompt: "hi".into(),
            max_requests: Some(4),
            steering: false,
        };
        let encoded = serde_json::to_value(&with_budget).unwrap();
        assert_eq!(encoded["max_requests"], 4);
        assert_eq!(
            serde_json::from_value::<Change>(encoded).unwrap(),
            with_budget
        );

        let finished: Change =
            serde_json::from_str(r#"{"kind":"finished","id":"a","status":"completed"}"#).unwrap();
        assert!(matches!(finished, Change::Finished { stats: None, .. }));
        assert!(
            serde_json::to_value(&finished)
                .unwrap()
                .get("stats")
                .is_none()
        );
        let with_stats = Change::Finished {
            id: "a".into(),
            status: Status::Completed,
            error: None,
            stats: Some(stats),
        };
        let encoded = serde_json::to_value(&with_stats).unwrap();
        assert!(encoded.get("stats").is_some());
        assert_eq!(
            serde_json::from_value::<Change>(encoded).unwrap(),
            with_stats
        );
    }

    #[test]
    fn snapshot_applies_budget_and_final_stats_without_touching_usage() {
        let stats = Box::new(crate::metrics::Stats::default());
        let mut model = Snapshot {
            choice: None,
            id: "s".into(),
            title: "test".into(),
            seq: 0,
            turns: vec![],
        };
        model
            .apply(&Event {
                seq: 1,
                change: Change::Queued {
                    id: "a".into(),
                    agent: None,
                    prompt: "hi".into(),
                    max_requests: Some(5),
                    steering: false,
                },
            })
            .unwrap();
        assert_eq!(model.turns[0].max_requests, Some(5));
        assert!(model.turns[0].stats.is_none());
        model
            .apply(&Event {
                seq: 2,
                change: Change::Started { id: "a".into() },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 3,
                change: Change::Usage {
                    id: "a".into(),
                    context_tokens: Some(42),
                },
            })
            .unwrap();
        assert_eq!(model.turns[0].context_tokens, Some(42));
        assert_eq!(model.turns[0].max_requests, Some(5));
        assert!(model.turns[0].stats.is_none());
        model
            .apply(&Event {
                seq: 4,
                change: Change::Finished {
                    id: "a".into(),
                    status: Status::Completed,
                    error: None,
                    stats: Some(stats.clone()),
                },
            })
            .unwrap();
        assert_eq!(model.turns[0].stats, Some(stats));
        assert_eq!(model.turns[0].context_tokens, Some(42));
        assert_eq!(model.turns[0].max_requests, Some(5));
    }

    #[test]
    fn web_requests_and_replies_round_trip_with_exact_actions() {
        let status = Request::Web {
            action: "status".into(),
            id: None,
        };
        status.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&status).unwrap(),
            serde_json::json!({"op": "web", "action": "status", "id": null})
        );
        let decoded: Request =
            serde_json::from_str(r#"{"op":"web","action":"devices","id":null}"#).unwrap();
        assert!(matches!(
            decoded,
            Request::Web { ref action, id: None } if action == "devices"
        ));
        Request::Web {
            action: "pair_view".into(),
            id: None,
        }
        .validate()
        .unwrap();
        Request::Web {
            action: "revoke".into(),
            id: Some("dev-1".into()),
        }
        .validate()
        .unwrap();
        assert!(
            Request::Web {
                action: "revoke".into(),
                id: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Web {
                action: "revoke".into(),
                id: Some("../bad".into()),
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Web {
                action: "status".into(),
                id: Some("dev-1".into()),
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Web {
                action: "unknown".into(),
                id: None,
            }
            .validate()
            .is_err()
        );

        let reply = Reply::Web {
            data: serde_json::json!({"url": "http://127.0.0.1:4321", "running": true}),
        };
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            serde_json::json!({
                "type": "web",
                "data": {"url": "http://127.0.0.1:4321", "running": true}
            })
        );
        let decoded: Reply = serde_json::from_str(
            r#"{"type":"web","data":{"url":"http://127.0.0.1:4321","running":false}}"#,
        )
        .unwrap();
        assert!(matches!(decoded, Reply::Web { data } if data["running"].as_bool() == Some(false)));
    }

    #[test]
    fn draft_requests_and_replies_round_trip() {
        let list = Request::Draft {
            session: "session-1".into(),
            text: None,
        };
        list.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            serde_json::json!({"op": "draft", "session": "session-1", "text": null})
        );
        let save = Request::Draft {
            session: "session-1".into(),
            text: Some("line one\nline two".into()),
        };
        save.validate().unwrap();
        let decoded: Request =
            serde_json::from_value(serde_json::to_value(&save).unwrap()).unwrap();
        assert!(matches!(
            decoded,
            Request::Draft { session, text: Some(text) }
                if session == "session-1" && text == "line one\nline two"
        ));
        assert!(
            Request::Draft {
                session: "../bad".into(),
                text: None,
            }
            .validate()
            .is_err()
        );

        let reply = Reply::Drafts {
            data: serde_json::json!({
                "drafts": [{
                    "device": "web",
                    "name": "laptop",
                    "text": "hello",
                    "revision": 2
                }]
            }),
        };
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            serde_json::json!({
                "type": "drafts",
                "data": {
                    "drafts": [{
                        "device": "web",
                        "name": "laptop",
                        "text": "hello",
                        "revision": 2
                    }]
                }
            })
        );
        let decoded: Reply = serde_json::from_value(serde_json::to_value(&reply).unwrap()).unwrap();
        assert!(matches!(decoded, Reply::Drafts { data } if data["drafts"][0]["text"] == "hello"));
    }

    #[test]
    fn details_request_parses_and_enforces_turn_bounds() {
        let request: Request = serde_json::from_value(serde_json::json!({
            "op": "details",
            "session": "session-1",
            "agent": "worker-1",
            "turns": ["turn-1", "turn-2"],
            "focus": {"Call": 3}
        }))
        .unwrap();
        assert!(matches!(
            &request,
            Request::Details { session, agent: Some(agent), turns, focus: Some(crate::detail::Kind::Call(3)) }
                if session == "session-1" && agent == "worker-1" && turns.len() == 2
        ));
        request.validate().unwrap();

        let optional: Request = serde_json::from_value(serde_json::json!({
            "op": "details",
            "session": "session-1",
            "turns": ["turn-1"]
        }))
        .unwrap();
        assert!(matches!(
            optional,
            Request::Details {
                agent: None,
                focus: None,
                ..
            }
        ));
        optional.validate().unwrap();

        let thinking: Request = serde_json::from_value(serde_json::json!({
            "op": "details",
            "session": "session-1",
            "turns": ["turn-1"],
            "focus": "Thinking"
        }))
        .unwrap();
        assert!(matches!(
            thinking,
            Request::Details {
                focus: Some(crate::detail::Kind::Thinking),
                ..
            }
        ));
        thinking.validate().unwrap();

        for turns in [
            Vec::<String>::new(),
            (0..=MAX_TURNS).map(|i| format!("turn-{i}")).collect(),
        ] {
            let invalid = Request::Details {
                session: "session-1".into(),
                agent: None,
                turns,
                focus: None,
            };
            assert!(invalid.validate().is_err());
        }
        assert!(
            Request::Details {
                session: "../bad".into(),
                agent: None,
                turns: vec!["turn-1".into()],
                focus: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Details {
                session: "session-1".into(),
                agent: Some("../bad".into()),
                turns: vec!["turn-1".into()],
                focus: None,
            }
            .validate()
            .is_err()
        );
        assert!(
            Request::Details {
                session: "session-1".into(),
                agent: None,
                turns: vec!["../bad".into()],
                focus: None,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn snapshot_tracks_and_clears_steering_across_guided_started_and_finished() {
        let mut model = Snapshot {
            choice: None,
            id: "s".into(),
            title: "test".into(),
            seq: 0,
            turns: vec![],
        };
        let queued_plain = serde_json::to_value(Change::Queued {
            id: "a".into(),
            agent: None,
            prompt: "hi".into(),
            max_requests: None,
            steering: false,
        })
        .unwrap();
        assert!(queued_plain.get("steering").is_none());
        let queued_steer = serde_json::to_value(Change::Queued {
            id: "s1".into(),
            agent: None,
            prompt: "steer".into(),
            max_requests: None,
            steering: true,
        })
        .unwrap();
        assert_eq!(queued_steer["steering"], true);

        model
            .apply(&Event {
                seq: 1,
                change: Change::Queued {
                    id: "a".into(),
                    agent: None,
                    prompt: "first".into(),
                    max_requests: None,
                    steering: false,
                },
            })
            .unwrap();
        assert!(!model.turns[0].steering);
        model
            .apply(&Event {
                seq: 2,
                change: Change::Started { id: "a".into() },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 3,
                change: Change::Queued {
                    id: "s1".into(),
                    agent: None,
                    prompt: "absorbed".into(),
                    max_requests: None,
                    steering: true,
                },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 4,
                change: Change::Queued {
                    id: "s2".into(),
                    agent: None,
                    prompt: "unabsorbed".into(),
                    max_requests: None,
                    steering: true,
                },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 5,
                change: Change::Queued {
                    id: "q1".into(),
                    agent: None,
                    prompt: "normal queue".into(),
                    max_requests: None,
                    steering: false,
                },
            })
            .unwrap();
        assert!(model.turns[1].steering);
        assert!(model.turns[2].steering);
        assert!(!model.turns[3].steering);

        model
            .apply(&Event {
                seq: 6,
                change: Change::Guided {
                    id: "a".into(),
                    input: Guidance {
                        id: "s1".into(),
                        prompt: "absorbed".into(),
                        at: Anchor { offset: 0, seq: 5 },
                    },
                },
            })
            .unwrap();
        assert_eq!(model.turns.len(), 3);
        assert_eq!(model.turns[0].guidance.len(), 1);
        assert_eq!(model.turns[1].id, "s2");
        assert!(model.turns[1].steering);

        model
            .apply(&Event {
                seq: 7,
                change: Change::Finished {
                    id: "a".into(),
                    status: Status::Completed,
                    error: None,
                    stats: None,
                },
            })
            .unwrap();
        assert!(!model.turns[0].steering);
        assert_eq!(model.turns[1].status, Status::Queued);
        assert!(!model.turns[1].steering);
        assert!(!model.turns[2].steering);

        // Even if a steering turn starts directly without an intervening finish,
        // Started clears steering.
        model
            .apply(&Event {
                seq: 8,
                change: Change::Queued {
                    id: "s3".into(),
                    agent: None,
                    prompt: "direct".into(),
                    max_requests: None,
                    steering: true,
                },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 9,
                change: Change::Started { id: "s2".into() },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 10,
                change: Change::Finished {
                    id: "s2".into(),
                    status: Status::Completed,
                    error: None,
                    stats: None,
                },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 11,
                change: Change::Finished {
                    id: "q1".into(),
                    status: Status::Cancelled,
                    error: None,
                    stats: None,
                },
            })
            .unwrap();
        model
            .apply(&Event {
                seq: 12,
                change: Change::Queued {
                    id: "s4".into(),
                    agent: None,
                    prompt: "still true".into(),
                    max_requests: None,
                    steering: true,
                },
            })
            .unwrap();
        assert!(model.turns.last().unwrap().steering);
        model
            .apply(&Event {
                seq: 13,
                change: Change::Started { id: "s3".into() },
            })
            .unwrap();
        assert_eq!(model.turns[model.turns.len() - 2].status, Status::Running);
        assert!(!model.turns[model.turns.len() - 2].steering);
    }

    #[test]
    fn structured_agent_targeting_supports_full_prompt_budget_and_rejects_images() {
        let full_prompt = "a".repeat(MAX_PROMPT_BYTES);
        let png = &crate::raster::test_png();
        let image = ImageData::from_bytes(png).unwrap();

        let submit = Request::Submit {
            route: None,
            session: "s1".into(),
            agent: Some("worker".into()),
            id: "t1".into(),
            prompt: full_prompt.clone(),
            images: vec![],
            max_requests: None,
        };
        submit.validate().unwrap();
        let json = serde_json::to_value(&submit).unwrap();
        assert_eq!(json["agent"], "worker");

        let steer = Request::Steer {
            route: None,
            session: "s1".into(),
            agent: Some("worker".into()),
            id: "t2".into(),
            prompt: full_prompt,
            images: vec![],
        };
        steer.validate().unwrap();

        let with_image = Request::Submit {
            route: None,
            session: "s1".into(),
            agent: Some("worker".into()),
            id: "t3".into(),
            prompt: "hi".into(),
            images: vec![image],
            max_requests: None,
        };
        assert!(with_image.validate().is_err());

        let bad_agent = Request::History {
            session: "s1".into(),
            agent: Some("../bad".into()),
            before: None,
        };
        assert!(bad_agent.validate().is_err());

        let good_history = Request::History {
            session: "s1".into(),
            agent: Some("worker".into()),
            before: Some("aid-0".into()),
        };
        good_history.validate().unwrap();

        let mut model = Snapshot {
            choice: None,
            id: "s1".into(),
            title: "test".into(),
            seq: 0,
            turns: vec![],
        };
        model
            .apply(&Event {
                seq: 1,
                change: Change::Queued {
                    id: "t1".into(),
                    agent: Some("worker".into()),
                    prompt: "check logs".into(),
                    max_requests: None,
                    steering: false,
                },
            })
            .unwrap();
        assert_eq!(model.turns[0].agent.as_deref(), Some("worker"));
    }

    #[test]
    fn auth_requests_and_replies_round_trip_and_validate() {
        assert_eq!(SERVICE_PROTOCOL, 7);
        let req = Request::Auth {
            action: crate::auth::AuthOp::Start {
                provider: "anthropic".into(),
                method: Some("browser".into()),
                domain: None,
            },
        };
        req.validate().unwrap();
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "op": "auth",
                "action": {
                    "kind": "start",
                    "provider": "anthropic",
                    "method": "browser"
                }
            })
        );
        let decoded: Request = serde_json::from_value(json).unwrap();
        decoded.validate().unwrap();

        let bad = Request::Auth {
            action: crate::auth::AuthOp::Poll {
                flow_id: "../bad".into(),
            },
        };
        assert!(bad.validate().is_err());

        let reply = Reply::Auth {
            data: crate::auth::AuthReply::Cancelled {
                flow_id: "flow-1".into(),
            },
        };
        let encoded = serde_json::to_value(&reply).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({
                "type": "auth",
                "data": {
                    "kind": "cancelled",
                    "flow_id": "flow-1"
                }
            })
        );
        let decoded: Reply = serde_json::from_value(encoded).unwrap();
        assert!(matches!(
            decoded,
            Reply::Auth {
                data: crate::auth::AuthReply::Cancelled { ref flow_id }
            } if flow_id == "flow-1"
        ));
    }
}
