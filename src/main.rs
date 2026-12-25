mod cli;
mod driver;
mod error;
mod exec_proxy;
mod platform;
mod probe;
mod protocol;
mod web;

use clap::Parser;
use cli::{
    ChatMode, Cli, Commands, DriverArg, OutputFormat, PiInstallArgs, QuotaArgs, RunArgs, ServeArgs,
    StatusArgs,
};
use driver::uia::UiaDriver;
use driver::{Driver, SessionTarget, TurnState};
use error::BridgeError;
use platform::GlobalMutexGuard;
use protocol::{now_unix_ts, StreamEvent};
use serde_json::json;
use std::io::{self, Read};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;
use web::gateway::{run_gateway_server, GatewayState};
use web::magpie_usage::{MagpieUsageRecord, MagpieUsageWriter};
use web::pool::{TurnRequest, WebPool, WebPoolConfig};

#[tokio::main]
async fn main() -> ExitCode {
    // All diagnostic logs go strictly to stderr so stdout remains clean for JSON/stream-json.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .without_time()
        .init();

    let cli = Cli::parse();
    let stream_json_errors = matches!(
        &cli.command,
        Commands::Run(RunArgs {
            format: OutputFormat::StreamJson,
            ..
        })
    );

    match dispatch(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let code = err.exit_code();
            if !matches!(err, BridgeError::Blocked { .. }) {
                let event = StreamEvent::Error {
                    code: err.error_code().to_string(),
                    message: err.to_string(),
                    ts: now_unix_ts(),
                };
                if let Ok(line) = serde_json::to_string(&event) {
                    if stream_json_errors {
                        println!("{line}");
                    } else {
                        eprintln!("{line}");
                    }
                } else {
                    eprintln!("error: {err}");
                }
            }
            ExitCode::from(code as u8)
        }
    }
}

async fn dispatch(cli: Cli) -> Result<(), BridgeError> {
    match cli.command {
        Commands::Serve(args) => serve_command(args).await,
        Commands::Probe(args) => {
            let report = probe::run_probe(&args).await?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| BridgeError::Other(e.into()))?
                );
            } else {
                probe::print_human_report(&report);
            }
            Ok(())
        }
        Commands::Run(args) => run_command(args).await,
        Commands::Status(args) => status_command(args).await,
        Commands::Quota(args) => quota_command(args).await,
        Commands::PiInstall(args) => pi_install_command(args),
    }
}

fn pi_install_command(args: PiInstallArgs) -> Result<(), BridgeError> {
    let path = args
        .models_json
        .unwrap_or_else(web::pi_config::resolve_pi_models_json_path);
    let status = web::pi_config::install_pi_provider_at(
        &path,
        &args.host,
        args.port,
        args.api_key.as_deref(),
    )
    .map_err(|e| BridgeError::Other(anyhow::anyhow!(e)))?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status)
                .map_err(|e| BridgeError::Other(e.into()))?
        );
    } else {
        println!(
            "Installed Pi provider '{}' -> {}",
            status.provider_name, status.models_json_path
        );
        println!(
            "Models ({}): {}",
            status.model_ids.len(),
            status.model_ids.join(", ")
        );
    }
    Ok(())
}

fn parse_authuser_list(raw: Option<&str>) -> Vec<u32> {
    let Some(s) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in s.split(',') {
        let t = part.trim().trim_start_matches('u').trim_start_matches('/');
        if let Ok(n) = t.parse::<u32>() {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

async fn serve_command(args: ServeArgs) -> Result<(), BridgeError> {
    let initial_authusers = parse_authuser_list(args.accounts.as_deref());
    let scheduling_strategy_override = match args.scheduling_strategy.as_deref() {
        Some(raw) => Some(
            web::accounts::SchedulingStrategy::from_str_opt(raw).ok_or_else(|| {
                BridgeError::Other(anyhow::anyhow!(
                    "不支持的调度策略 '{raw}'（可选 relay | model_routing | load_balance）"
                ))
            })?,
        ),
        None => None,
    };
    let quota_patrol_override = args.quota_patrol_interval.map(|secs| {
        web::accounts::QuotaPatrolConfig {
            enabled: true,
            interval_secs: secs.clamp(
                web::accounts::MIN_PATROL_INTERVAL_SECS,
                web::accounts::MAX_PATROL_INTERVAL_SECS,
            ),
            only_when_idle: true,
        }
    });
    let pool_cfg = WebPoolConfig {
        cdp_port: args.cdp_port,
        chrome_path: args.chrome_path,
        profile_dir: args.profile_dir,
        app_url: args.app_url,
        headless: Some(args.headless),
        max_concurrency: args.max_concurrency,
        max_idle_tabs: args.max_idle_tabs,
        min_interval_ms: args.min_interval_ms,
        request_timeout_secs: args.timeout,
        stall_timeout_secs: args.stall_timeout,
        default_task_mode: args.mode == ChatMode::Task,
        default_permission_mode: args.permission_mode,
        default_thinking_level: args
            .thinking
            .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto")),
        txt_upload_threshold: args.txt_upload_threshold,
        accounts_path: None,
        initial_authusers,
        auto_relay: !args.no_relay,
        auto_relay_override: args.no_relay.then_some(false),
        scheduling_strategy_override,
        quota_patrol_override,
        default_quota_cooldown_secs: args.quota_cooldown_secs,
        temporary_chat: !args.no_temp_chat,
    };

    let pool = WebPool::start(pool_cfg).await?;
    let magpie_usage = Arc::new(MagpieUsageWriter::new(
        !args.no_magpie_usage,
        args.magpie_usage_path,
    ));
    let state = GatewayState::new(pool, magpie_usage, !args.no_tool_bridge, args.api_key);

    if args.open {
        let url = format!("http://{}:{}/", args.host, args.port);
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .spawn();
    }

    run_gateway_server(&args.host, args.port, state).await
}

async fn run_command(args: RunArgs) -> Result<(), BridgeError> {
    let raw_prompt = load_prompt(&args)?;
    let started = Instant::now();

    // Default (`auto`) and `cdp` now drive Gemini Web directly via Chrome CDP (Task mode by default).
    if matches!(args.driver, DriverArg::Auto | DriverArg::Cdp) {
        return run_web_cdp_command(args, raw_prompt, started).await;
    }

    let deadline = started + Duration::from_secs(args.timeout);

    // Legacy desktop UIA path: acquire global Windows Named Mutex so concurrent invocations queue cleanly.
    let fmt = args.format;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _global_lock = tokio::task::spawn_blocking(move || {
        GlobalMutexGuard::acquire(remaining, || {
            emit_event(
                fmt,
                &StreamEvent::Status {
                    state: "queued".to_string(),
                    ts: now_unix_ts(),
                },
            );
        })
    })
    .await
    .map_err(|e| BridgeError::Other(e.into()))??;

    let driver: Box<dyn Driver> =
        Box::new(UiaDriver::attach_with_permission_mode(args.permission_mode)?);

    let session_target = if args.new_chat {
        SessionTarget::NewChat {
            task_mode: args.mode == ChatMode::Task || args.folder.is_some() || args.exec_proxy,
            folder: args.folder.clone(),
        }
    } else if let Some(title) = args.session.clone() {
        SessionTarget::Title(title)
    } else {
        SessionTarget::Current
    };

    let session_name = driver.switch_or_new_session(session_target).await?;

    emit_event(
        args.format,
        &StreamEvent::Init {
            driver: driver.kind().as_str().to_string(),
            session: session_name,
            ts: now_unix_ts(),
        },
    );

    let workdir = match &args.workdir {
        Some(p) => p.clone(),
        None => std::env::current_dir().map_err(|e| BridgeError::Other(e.into()))?,
    };

    let exec_cfg = build_exec_config(&args);
    let mut current_prompt = if args.exec_proxy {
        exec_proxy::wrap_initial_prompt(&raw_prompt, &workdir, args.exec_backend)
    } else {
        raw_prompt
    };

    let mut step = 0usize;
    let final_content = loop {
        let reply =
            execute_single_turn(driver.as_ref(), &current_prompt, deadline, args.format).await?;

        if !args.exec_proxy {
            break reply;
        }

        let commands = exec_proxy::extract_exec_blocks(&reply);
        if commands.is_empty() || step >= args.max_steps {
            break reply;
        }

        step += 1;
        let mut outcomes = Vec::with_capacity(commands.len());
        for command in commands {
            let outcome = exec_proxy::execute_local_step(&command, &workdir, &exec_cfg).await;
            emit_event(
                args.format,
                &StreamEvent::Exec {
                    step,
                    command: outcome.command.clone(),
                    exit_code: outcome.exit_code,
                    stdout: outcome.stdout.clone(),
                    stderr: outcome.stderr.clone(),
                    duration_ms: outcome.duration_ms,
                    timed_out: outcome.timed_out,
                    ts: now_unix_ts(),
                },
            );
            outcomes.push(outcome);
        }

        current_prompt = exec_proxy::format_exec_feedback(step, args.exec_backend, &outcomes);
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    emit_final_output(args.format, final_content, duration_ms);
    Ok(())
}

async fn run_web_cdp_command(
    args: RunArgs,
    raw_prompt: String,
    started: Instant,
) -> Result<(), BridgeError> {
    let task_mode = args.mode == ChatMode::Task || args.exec_proxy;
    let pool = WebPool::start(WebPoolConfig {
        cdp_port: args.cdp_port,
        headless: if args.headless { Some(true) } else { None },
        max_concurrency: 1,
        max_idle_tabs: 1,
        request_timeout_secs: args.timeout,
        stall_timeout_secs: args.stall_timeout,
        default_task_mode: task_mode,
        default_permission_mode: args.permission_mode,
        default_thinking_level: args
            .thinking
            .clone()
            .filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto")),
        ..WebPoolConfig::default()
    })
    .await?;

    let session_key = if args.new_chat {
        Some(format!("cli_{}", uuid::Uuid::new_v4().simple()))
    } else if let Some(s) = args.session.clone() {
        Some(s)
    } else if args.exec_proxy {
        Some(format!("cli_exec_{}", uuid::Uuid::new_v4().simple()))
    } else {
        None
    };

    emit_event(
        args.format,
        &StreamEvent::Init {
            driver: "web_cdp".to_string(),
            session: session_key
                .clone()
                .unwrap_or_else(|| "ephemeral".to_string()),
            ts: now_unix_ts(),
        },
    );

    let workdir = match &args.workdir {
        Some(p) => p.clone(),
        None => std::env::current_dir().map_err(|e| BridgeError::Other(e.into()))?,
    };
    let exec_cfg = build_exec_config(&args);

    let mut current_prompt = if args.exec_proxy {
        exec_proxy::wrap_initial_prompt(&raw_prompt, &workdir, args.exec_backend)
    } else {
        raw_prompt
    };

    let mut step = 0usize;
    let final_content = loop {
        emit_event(
            args.format,
            &StreamEvent::Status {
                state: "sending".to_string(),
                ts: now_unix_ts(),
            },
        );

        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let fmt_for_delta = args.format;
        let delta_forwarder = tokio::spawn(async move {
            let mut emitted_generating = false;
            while let Some(chunk) = delta_rx.recv().await {
                if !emitted_generating {
                    emitted_generating = true;
                    emit_event(
                        fmt_for_delta,
                        &StreamEvent::Status {
                            state: "generating".to_string(),
                            ts: now_unix_ts(),
                        },
                    );
                }
                emit_event(
                    fmt_for_delta,
                    &StreamEvent::Delta {
                        text: chunk,
                        ts: now_unix_ts(),
                    },
                );
            }
        });

        let resp_res = pool
            .execute_turn_with_stream(
                TurnRequest {
                    session_key: session_key.clone(),
                    model: args.model.clone(),
                    thinking_level: None,
                    include_thoughts: false,
                    full_prompt: current_prompt.clone(),
                    delta_prompt: Some(current_prompt.clone()),
                    full_attachments: Default::default(),
                    delta_attachments: Default::default(),
                    task_mode: Some(task_mode),
                    permission_mode: Some(args.permission_mode),
                    account_id: args.account.clone(),
                },
                Some(delta_tx),
            )
            .await;
        let _ = delta_forwarder.await;
        let resp = resp_res?;
        for p in &resp.permissions_handled {
            emit_event(
                args.format,
                &StreamEvent::PermissionHandled {
                    mode: p.mode.clone(),
                    decision: p.decision.clone(),
                    kind: p.kind.clone(),
                    title: p.title.clone(),
                    targets: p.targets.clone(),
                    ts: p.ts,
                },
            );
        }
        let magpie_writer = MagpieUsageWriter::new(true, None);
        magpie_writer.record(&MagpieUsageRecord {
            session: session_key.clone().unwrap_or_default(),
            native_session: session_key.clone(),
            response_id: None,
            harness: "gemini-bridge-cli".to_string(),
            provider_account: resp.account_display.clone(),
            requested_model: args.model.clone(),
            served_model: resp.model_used.clone(),
            effort: resp.effort_used.clone(),
            status: 200,
            error: None,
            tries: resp.tries,
            input_tokens: resp.input_tokens,
            output_tokens: resp.output_tokens,
            duration_ms: resp.duration_ms,
            ttft_ms: resp.ttft_ms,
            stop_reason: "stop".to_string(),
            user_agent: Some("gemini-bridge-cli".to_string()),
        });

        if !args.exec_proxy {
            break resp.content;
        }

        let commands = exec_proxy::extract_exec_blocks(&resp.content);
        if commands.is_empty() || step >= args.max_steps {
            break resp.content;
        }

        step += 1;
        let mut outcomes = Vec::with_capacity(commands.len());
        for command in commands {
            let outcome = exec_proxy::execute_local_step(&command, &workdir, &exec_cfg).await;
            emit_event(
                args.format,
                &StreamEvent::Exec {
                    step,
                    command: outcome.command.clone(),
                    exit_code: outcome.exit_code,
                    stdout: outcome.stdout.clone(),
                    stderr: outcome.stderr.clone(),
                    duration_ms: outcome.duration_ms,
                    timed_out: outcome.timed_out,
                    ts: now_unix_ts(),
                },
            );
            outcomes.push(outcome);
        }

        current_prompt = exec_proxy::format_exec_feedback(step, args.exec_backend, &outcomes);
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    emit_final_output(args.format, final_content, duration_ms);
    Ok(())
}

fn build_exec_config(args: &RunArgs) -> exec_proxy::ExecConfig {
    let pi_cmd = args
        .pi_cmd
        .clone()
        .or_else(|| std::env::var("GEMINI_BRIDGE_PI_CMD").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "pi".to_string());
    let pi_args_raw = args
        .pi_args
        .clone()
        .or_else(|| std::env::var("GEMINI_BRIDGE_PI_ARGS").ok());

    exec_proxy::ExecConfig {
        backend: args.exec_backend,
        pi_cmd,
        pi_args: pi_args_raw
            .as_deref()
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default(),
        timeout_secs: args.cmd_timeout,
    }
}

fn emit_final_output(format: OutputFormat, content: String, duration_ms: u64) {
    match format {
        OutputFormat::StreamJson => {
            emit_event(
                format,
                &StreamEvent::Result {
                    content,
                    duration_ms,
                    ts: now_unix_ts(),
                },
            );
        }
        OutputFormat::Text => {
            println!("{content}");
        }
    }
}

async fn execute_single_turn(
    driver: &dyn Driver,
    prompt: &str,
    deadline: Instant,
    format: OutputFormat,
) -> Result<String, BridgeError> {
    emit_event(
        format,
        &StreamEvent::Status {
            state: "sending".to_string(),
            ts: now_unix_ts(),
        },
    );

    if let Err(err) = driver.send_prompt(prompt).await {
        if let BridgeError::Blocked {
            ref reason,
            ref detail,
        } = err
        {
            emit_event(
                format,
                &StreamEvent::Blocked {
                    reason: reason.clone(),
                    detail: detail.clone(),
                    ts: now_unix_ts(),
                },
            );
        }
        return Err(err);
    }

    let mut last_emitted_state = "sending".to_string();

    loop {
        if Instant::now() >= deadline {
            return Err(BridgeError::Timeout(
                "Timed out waiting for Gemini reply".to_string(),
            ));
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        match driver.poll_state().await? {
            TurnState::Idle | TurnState::Sending => {}
            TurnState::Generating => {
                if last_emitted_state != "generating" {
                    last_emitted_state = "generating".to_string();
                    emit_event(
                        format,
                        &StreamEvent::Status {
                            state: "generating".to_string(),
                            ts: now_unix_ts(),
                        },
                    );
                }
            }
            TurnState::Completed => break,
            TurnState::Blocked { reason, detail } => {
                emit_event(
                    format,
                    &StreamEvent::Blocked {
                        reason: reason.clone(),
                        detail: detail.clone(),
                        ts: now_unix_ts(),
                    },
                );
                return Err(BridgeError::Blocked { reason, detail });
            }
            TurnState::TimedOut => {
                return Err(BridgeError::Timeout("Driver reported timeout".to_string()));
            }
            TurnState::Error(msg) => {
                return Err(BridgeError::CaptureFailed(msg));
            }
        }
    }

    driver.capture_last_reply().await
}

async fn status_command(args: StatusArgs) -> Result<(), BridgeError> {
    match UiaDriver::attach_default() {
        Ok(driver) => {
            let state = driver.inspect_status().await?;
            let (state_str, detail) = match &state {
                TurnState::Idle => ("idle", None),
                TurnState::Generating => ("generating", None),
                TurnState::Blocked { detail, .. } => ("blocked", Some(detail.clone())),
                _ => ("busy", None),
            };
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "online": true,
                        "driver": "uia",
                        "window_title": driver.window_title,
                        "state": state_str,
                        "detail": detail,
                        "ts": now_unix_ts()
                    }))
                    .map_err(|e| BridgeError::Other(e.into()))?
                );
            } else {
                println!(
                    "online=true state={state_str} window='{}'",
                    driver.window_title
                );
                if let Some(d) = detail {
                    println!("detail={d}");
                }
            }
            Ok(())
        }
        Err(BridgeError::WindowNotFound(msg)) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "online": false,
                        "state": "offline",
                        "detail": msg,
                        "ts": now_unix_ts()
                    }))
                    .map_err(|e| BridgeError::Other(e.into()))?
                );
            } else {
                println!("online=false state=offline ({msg})");
            }
            Ok(())
        }
        Err(other) => Err(other),
    }
}

async fn quota_command(args: QuotaArgs) -> Result<(), BridgeError> {
    let initial_authusers = parse_authuser_list(args.accounts.as_deref());
    let pool = WebPool::start(WebPoolConfig {
        cdp_port: args.cdp_port,
        max_concurrency: 1,
        max_idle_tabs: 1,
        initial_authusers,
        ..WebPoolConfig::default()
    })
    .await?;

    if args.discover {
        let _ = pool.discover_signed_in_accounts(4).await;
    }
    let reports = pool.probe_all_accounts_quota().await;
    let snapshots = pool.accounts_manager().list_snapshots();

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "active_account_id": pool.accounts_manager().active_target().id,
                "auto_relay": pool.accounts_manager().auto_relay_enabled(),
                "accounts": snapshots,
                "reports": reports,
                "ts": now_unix_ts()
            }))
            .map_err(|e| BridgeError::Other(e.into()))?
        );
    } else {
        println!("=== Gemini Bridge 多账号与限额状态 ===");
        for snap in &snapshots {
            let active_tag = if snap.active { "*" } else { " " };
            let email = snap.email.as_deref().unwrap_or(&snap.label);
            let tier = snap.plan_tier.as_deref().unwrap_or("Unknown");
            println!(
                "[{active_tag}] {} (u/{}) | {} | 套餐: {} | 状态: {:?} | 冷却: {}s",
                snap.id, snap.authuser, email, tier, snap.status, snap.cooldown_remaining_secs
            );
            if let Some(ref hint) = snap.reset_hint {
                println!("    重置提示: {hint}");
            }
            if let Some(ref rep) = snap.quota_report {
                for b in &rep.banners {
                    println!("    [提示] {b}");
                }
                for m in &rep.models {
                    let note = m.note.as_deref().unwrap_or("");
                    println!("    - {} ({}) : {} {}", m.label, m.model_id, m.status, note);
                }
            }
        }
    }
    Ok(())
}

fn load_prompt(args: &RunArgs) -> Result<String, BridgeError> {
    if let Some(text) = &args.prompt {
        return Ok(text.clone());
    }
    if let Some(path) = &args.prompt_file {
        let text = std::fs::read_to_string(path).map_err(|e| {
            BridgeError::Other(anyhow::anyhow!("Failed to read {}: {e}", path.display()))
        })?;
        return Ok(text);
    }
    if args.stdin {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| BridgeError::Other(anyhow::anyhow!("Failed to read stdin: {e}")))?;
        return Ok(buf);
    }
    Err(BridgeError::Other(anyhow::anyhow!(
        "One of --prompt, --prompt-file, or --stdin is required"
    )))
}

fn emit_event(format: OutputFormat, event: &StreamEvent) {
    if matches!(format, OutputFormat::StreamJson) {
        if let Ok(line) = serde_json::to_string(event) {
            println!("{line}");
        }
    }
}
