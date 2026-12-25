use crate::web::permissions::PermissionMode;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "gemini-bridge",
    version,
    about = "Windows Rust CLI & local OpenAI/Anthropic gateway bridging Gemini Web (CDP + Task Mode) with concurrency control"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the local OpenAI/Anthropic HTTP gateway & live concurrency console backed by Chrome CDP (Gemini Web)
    Serve(ServeArgs),

    /// Probe local Gemini desktop process, window, underlying framework, CDP availability, and UIA tree
    Probe(ProbeArgs),

    /// Send a prompt to Gemini (Web CDP by default, or legacy desktop UIA) and stream structured events to stdout
    Run(RunArgs),

    /// Check whether Gemini desktop is online, idle, generating, or waiting for confirmation
    Status(StatusArgs),

    /// Query signed-in Google accounts and per-model quota availability on Gemini Web
    Quota(QuotaArgs),

    /// Register or update gemini-bridge provider in Pi's ~/.pi/agent/models.json (Flow Coding Pi backend ready)
    PiInstall(PiInstallArgs),
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Loopback bind host for the local gateway and console
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Loopback port for the local gateway and console
    #[arg(long, default_value_t = 14328)]
    pub port: u16,

    /// Chrome/Edge remote debugging port (CDP)
    #[arg(long, default_value_t = 9222)]
    pub cdp_port: u16,

    /// Optional explicit path to chrome.exe or msedge.exe
    #[arg(long)]
    pub chrome_path: Option<PathBuf>,

    /// Optional Chrome user-data-dir for persistent Google login state
    #[arg(long)]
    pub profile_dir: Option<PathBuf>,

    /// Optional explicit Gemini Web entry URL (auto-discovered from Chrome tabs if omitted)
    #[arg(long)]
    pub app_url: Option<String>,

    /// Maximum number of Gemini Web tabs generating concurrently
    #[arg(long, default_value_t = 2)]
    pub max_concurrency: usize,

    /// Maximum idle session tabs kept warm in the LRU pool
    #[arg(long, default_value_t = 6)]
    pub max_idle_tabs: usize,

    /// Minimum stagger interval between two tab send actions in milliseconds
    #[arg(long, default_value_t = 400)]
    pub min_interval_ms: u64,

    /// Per-request timeout in seconds (including concurrency queue wait)
    #[arg(long, default_value_t = 180)]
    pub timeout: u64,

    /// DOM-progress stall watchdog timeout in seconds before auto-stopping and retrying (0 disables)
    #[arg(long, default_value_t = 15)]
    pub stall_timeout: u64,

    /// Default Gemini Web mode for new chats (defaults to chat / 对话模式 for low latency)
    #[arg(long, value_enum, default_value_t = ChatMode::Chat)]
    pub mode: ChatMode,

    /// Permission confirmation card handling mode: bypass (default, auto-click Allow), deny, fail-fast, or project
    #[arg(long, value_enum, default_value_t = PermissionMode::Bypass)]
    pub permission_mode: PermissionMode,

    /// Default Gemini Web thinking level for new chats (auto, low, medium, high)
    #[arg(long)]
    pub thinking: Option<String>,

    /// Prompts longer than this byte threshold are uploaded as a .txt attachment (0 disables)
    #[arg(long, default_value_t = 24_000)]
    pub txt_upload_threshold: usize,

    /// Disable prompt-tag Tool Call Bridge for OpenAI/Anthropic function tools
    #[arg(long)]
    pub no_tool_bridge: bool,

    /// Optional access key checked via Authorization: Bearer or x-api-key
    #[arg(long)]
    pub api_key: Option<String>,

    /// Launch Chrome/Edge in headless mode (--headless=new) with no visible browser window
    #[arg(long)]
    pub headless: bool,

    /// Automatically open the embedded Harness Web Client in the default browser on startup
    #[arg(long)]
    pub open: bool,

    /// Comma-separated Google Chrome authuser indices to pre-register (e.g. 0,1,2)
    #[arg(long)]
    pub accounts: Option<String>,

    /// Disable automatic A -> B -> C account relay when quota is exhausted
    #[arg(long)]
    pub no_relay: bool,

    /// Default quota cooldown duration in seconds when reset time is not specified
    #[arg(long, default_value_t = 1800)]
    pub quota_cooldown_secs: u64,

    /// Optional multi-account scheduling strategy override: relay, model_routing, or load_balance
    #[arg(long)]
    pub scheduling_strategy: Option<String>,

    /// Optional low-frequency background quota patrol interval in seconds (60..=86400; enables patrol when set)
    #[arg(long)]
    pub quota_patrol_interval: Option<u64>,

    /// Disable writing usage records to Magpie HUD / Flow Coding usage.jsonl
    #[arg(long)]
    pub no_magpie_usage: bool,

    /// Override path to Magpie HUD usage.jsonl ledger
    #[arg(long)]
    pub magpie_usage_path: Option<PathBuf>,

    /// Disable Temporary Chat (临时对话) mode and save conversations to Gemini Web sidebar history
    #[arg(long)]
    pub no_temp_chat: bool,
}

#[derive(Debug, Args)]
pub struct ProbeArgs {
    /// Output machine-readable JSON to stdout
    #[arg(long)]
    pub json: bool,

    /// Maximum UIA tree traversal depth
    #[arg(long, default_value_t = 8)]
    pub depth: usize,

    /// Maximum number of UIA nodes to visit before truncating
    #[arg(long, default_value_t = 400)]
    pub max_nodes: usize,

    /// Optional custom case-insensitive filter keyword for window title / process name
    #[arg(long)]
    pub filter: Option<String>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Inline prompt text
    #[arg(long, conflicts_with_all = ["prompt_file", "stdin"])]
    pub prompt: Option<String>,

    /// Path to a UTF-8 file containing the prompt
    #[arg(long, conflicts_with_all = ["prompt", "stdin"])]
    pub prompt_file: Option<PathBuf>,

    /// Read prompt from stdin
    #[arg(long, conflicts_with_all = ["prompt", "prompt_file"])]
    pub stdin: bool,

    /// Start a new chat session before sending the prompt
    #[arg(long, conflicts_with = "session")]
    pub new_chat: bool,

    /// Switch to / pin a specific session key or title before sending
    #[arg(long, conflicts_with = "new_chat")]
    pub session: Option<String>,

    /// New-chat mode: task (任务, default) or chat (对话)
    #[arg(long, value_enum, default_value_t = ChatMode::Task)]
    pub mode: ChatMode,

    /// Permission confirmation card handling mode: bypass (default, auto-click Allow), deny, fail-fast, or project
    #[arg(long, value_enum, default_value_t = PermissionMode::Bypass)]
    pub permission_mode: PermissionMode,

    /// Folder name or path to select in desktop Task mode (legacy UIA driver)
    #[arg(long)]
    pub folder: Option<String>,

    /// Driver backend selection (auto defaults to Web CDP)
    #[arg(long, value_enum, default_value_t = DriverArg::Auto)]
    pub driver: DriverArg,

    /// Chrome/Edge remote debugging port for Web CDP driver
    #[arg(long, default_value_t = 9222)]
    pub cdp_port: u16,

    /// Launch Chrome/Edge in headless mode (--headless=new) when using Web CDP driver
    #[arg(long)]
    pub headless: bool,

    /// Model tier to select on Gemini Web (e.g. gemini-web-auto, gemini-4-helium, gemini-4-neon, gemini-4-carbon)
    #[arg(long, default_value = "gemini-web-auto")]
    pub model: String,

    /// Thinking level override on Gemini Web (auto, low, medium, high — works in Task mode via protocol injection)
    #[arg(long)]
    pub thinking: Option<String>,

    /// Optional account ID override (e.g. u0, u1) when running against multiple accounts
    #[arg(long)]
    pub account: Option<String>,

    /// Timeout in seconds for waiting on completion (including queue wait)
    #[arg(long, default_value_t = 180)]
    pub timeout: u64,

    /// DOM-progress stall watchdog timeout in seconds before auto-stopping and retrying (0 disables)
    #[arg(long, default_value_t = 15)]
    pub stall_timeout: u64,

    /// Output format on stdout
    #[arg(long, value_enum, default_value_t = OutputFormat::StreamJson)]
    pub format: OutputFormat,

    /// Enable local execution proxy mode (Gemini acts as dialogue I/O only;
    /// tasks/commands inside ```gemini-exec``` blocks are executed locally and fed back)
    #[arg(long)]
    pub exec_proxy: bool,

    /// Execution backend for --exec-proxy mode: pi (default, delegates to local pi + fast model) or shell (PowerShell)
    #[arg(long, value_enum, default_value_t = ExecBackend::Pi)]
    pub exec_backend: ExecBackend,

    /// Path or executable name for `pi` CLI when --exec-backend=pi (env: GEMINI_BRIDGE_PI_CMD, default: "pi")
    #[arg(long)]
    pub pi_cmd: Option<String>,

    /// Extra space-separated CLI arguments passed to `pi` before `-p <task>` (env: GEMINI_BRIDGE_PI_ARGS)
    #[arg(long)]
    pub pi_args: Option<String>,

    /// Working directory for --exec-proxy commands (defaults to current directory)
    #[arg(long)]
    pub workdir: Option<PathBuf>,

    /// Maximum local execution rounds in --exec-proxy mode
    #[arg(long, default_value_t = 6)]
    pub max_steps: usize,

    /// Per-step execution timeout in seconds for --exec-proxy mode
    #[arg(long, default_value_t = 90)]
    pub cmd_timeout: u64,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Output machine-readable JSON to stdout
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct QuotaArgs {
    /// Chrome/Edge remote debugging port (CDP)
    #[arg(long, default_value_t = 9222)]
    pub cdp_port: u16,

    /// Comma-separated Google authuser indices to check (e.g. 0,1,2)
    #[arg(long)]
    pub accounts: Option<String>,

    /// Scan Chrome profile slots (/u/0..3) to auto-discover signed-in Google accounts before probing
    #[arg(long)]
    pub discover: bool,

    /// Output machine-readable JSON to stdout
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct PiInstallArgs {
    /// Gateway host written into Pi models.json baseUrl
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Gateway port written into Pi models.json baseUrl
    #[arg(long, default_value_t = 14328)]
    pub port: u16,

    /// Optional API key written into Pi models.json
    #[arg(long)]
    pub api_key: Option<String>,

    /// Optional explicit path to Pi models.json
    #[arg(long)]
    pub models_json: Option<PathBuf>,

    /// Output machine-readable JSON to stdout
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum DriverArg {
    Auto,
    Cdp,
    Uia,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum OutputFormat {
    StreamJson,
    Text,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ChatMode {
    Chat,
    Task,
}

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum ExecBackend {
    Pi,
    Shell,
}
