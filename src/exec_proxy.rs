//! Local execution proxy for `--exec-proxy` mode.
//! Gemini acts strictly as dialogue I/O; any ```gemini-exec``` fenced block is executed locally
//! by `gemini-bridge` (defaulting to `pi` + fast model, or PowerShell via `--exec-backend shell`)
//! and only concise incremental results / diffs are fed back to Gemini.

use crate::cli::ExecBackend;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

const MAX_OUTPUT_CHARS: usize = 10_000;

#[derive(Debug, Clone)]
pub struct ExecConfig {
    pub backend: ExecBackend,
    pub pi_cmd: String,
    pub pi_args: Vec<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct ExecOutcome {
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

/// Wrap the initial user prompt in natural collaborative phrasing tailored to the chosen backend.
pub fn wrap_initial_prompt(user_prompt: &str, workdir: &Path, backend: ExecBackend) -> String {
    match backend {
        ExecBackend::Pi => format!(
            "请帮我完成下面的任务。我本机配了一个极速编码执行助手（pi），可以代你一次性完成多文件检索、代码修改和编译测试，并把精简的执行结果和变更 diff 贴回给你（当前工作目录：{}）。\n\
本轮涉及本地文件读取、修改或命令执行时，请统一把要交给本地执行助手的子任务描述写在 ```gemini-exec 代码块中返回（尽量把相关操作合并成 1 个清晰子任务，不要直接猜测文件内容）；我用 pi 执行完后会把结果和 diff 贴给你，拿到足够信息后再给出最终答复（最终答复不要包含 gemini-exec 代码块）。\n\n\
任务：{}",
            workdir.display(),
            user_prompt
        ),
        ExecBackend::Shell => format!(
            "请帮我完成下面的任务。我会在本机 PowerShell 中代你运行命令并把执行结果贴回给你（当前工作目录：{}）。\n\
如果你需要先查看本地文件或运行命令，请直接把需要我运行的 PowerShell 命令放在 ```gemini-exec 代码块中返回（每次 1 个代码块即可，不要猜测文件内容）；我运行后会把输出贴给你，等你拿到结果后再给出最终答复（最终答复不要包含 gemini-exec 代码块）。\n\n\
任务：{}",
            workdir.display(),
            user_prompt
        ),
    }
}

/// Extract all fenced code blocks tagged `gemini-exec` from a Markdown reply.
pub fn extract_exec_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut in_block = false;
    let mut buf = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();
        if !in_block {
            if let Some(rest) = trimmed.strip_prefix("```") {
                if rest.trim().eq_ignore_ascii_case("gemini-exec") {
                    in_block = true;
                    buf.clear();
                }
            }
        } else if trimmed == "```" {
            let cmd = buf.join("\n").trim().to_string();
            if !cmd.is_empty() {
                blocks.push(cmd);
            }
            in_block = false;
            buf.clear();
        } else {
            buf.push(line);
        }
    }

    blocks
}

/// Execute a single `gemini-exec` payload using the configured local backend (`pi` or PowerShell).
pub async fn execute_local_step(payload: &str, workdir: &Path, cfg: &ExecConfig) -> ExecOutcome {
    match cfg.backend {
        ExecBackend::Pi => execute_via_pi(payload, workdir, cfg).await,
        ExecBackend::Shell => execute_via_shell(payload, workdir, cfg.timeout_secs).await,
    }
}

async fn execute_via_pi(task: &str, workdir: &Path, cfg: &ExecConfig) -> ExecOutcome {
    let started = Instant::now();
    // On Windows, `pi` is commonly installed as `pi.cmd` (npm global shim), so invoke via
    // `cmd /C` when the configured command doesn't end in `.exe` to ensure `.cmd`/`.bat` resolution.
    let mut cmd = if cfg.pi_cmd.to_lowercase().ends_with(".exe") {
        let mut c = Command::new(&cfg.pi_cmd);
        for arg in &cfg.pi_args {
            c.arg(arg);
        }
        c.arg("-p").arg(task);
        c
    } else {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&cfg.pi_cmd);
        for arg in &cfg.pi_args {
            c.arg(arg);
        }
        c.arg("-p").arg(task);
        c
    };

    cmd.current_dir(workdir)
        .env("GEMINI_BRIDGE_EXEC_PROXY", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    run_child_with_timeout(cmd, task, cfg.timeout_secs, started).await
}

async fn execute_via_shell(command: &str, workdir: &Path, timeout_secs: u64) -> ExecOutcome {
    let started = Instant::now();
    let shell = if which_pwsh_exists() {
        "pwsh"
    } else {
        "powershell"
    };

    let mut cmd = Command::new(shell);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", command])
        .current_dir(workdir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    run_child_with_timeout(cmd, command, timeout_secs, started).await
}

async fn run_child_with_timeout(
    mut cmd: Command,
    label: &str,
    timeout_secs: u64,
    started: Instant,
) -> ExecOutcome {
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ExecOutcome {
                command: label.to_string(),
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("Failed to spawn executor: {e}"),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
            };
        }
    };

    let child_pid = child.id();
    let mut step_job = child_pid.and_then(step_job::StepProcessTreeJob::create_and_assign);

    let outcome = match tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(output)) => {
            let stdout = truncate_middle(&String::from_utf8_lossy(&output.stdout));
            let stderr = truncate_middle(&String::from_utf8_lossy(&output.stderr));
            let exit_code = output.status.code().unwrap_or(-1);
            ExecOutcome {
                command: label.to_string(),
                exit_code,
                stdout,
                stderr,
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
            }
        }
        Ok(Err(e)) => ExecOutcome {
            command: label.to_string(),
            exit_code: -1,
            stdout: String::new(),
            stderr: format!("Executor wait error: {e}"),
            duration_ms: started.elapsed().as_millis() as u64,
            timed_out: false,
        },
        Err(_) => {
            step_job::terminate_step_tree(child_pid, &mut step_job);
            ExecOutcome {
                command: label.to_string(),
                exit_code: 124,
                stdout: String::new(),
                stderr: format!("Execution timed out after {timeout_secs}s"),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: true,
            }
        }
    };

    // Dropping `step_job` (configured with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE) also sweeps
    // any stray descendants left behind by wrapper scripts (e.g. `cmd /C pi ...`) after step exit.
    drop(step_job);
    outcome
}

#[cfg(windows)]
mod step_job {
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    #[cfg(test)]
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[cfg(test)]
    const STILL_ACTIVE: u32 = 259;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        #[cfg(test)]
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: u32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct StepProcessTreeJob {
        handle: usize,
    }

    impl StepProcessTreeJob {
        pub fn create_and_assign(pid: u32) -> Option<Self> {
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set_ok = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if set_ok == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }
            let proc_handle =
                unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                unsafe { CloseHandle(job) };
                return None;
            }
            let assigned = unsafe { AssignProcessToJobObject(job, proc_handle) };
            unsafe { CloseHandle(proc_handle) };
            if assigned == 0 {
                unsafe { CloseHandle(job) };
                return None;
            }
            Some(Self {
                handle: job as usize,
            })
        }

        pub fn terminate(&mut self) -> bool {
            if self.handle == 0 {
                return false;
            }
            let h = self.handle as *mut c_void;
            let ok = unsafe { TerminateJobObject(h, 1) } != 0;
            unsafe { CloseHandle(h) };
            self.handle = 0;
            ok
        }
    }

    impl Drop for StepProcessTreeJob {
        fn drop(&mut self) {
            if self.handle != 0 {
                unsafe { CloseHandle(self.handle as *mut c_void) };
                self.handle = 0;
            }
        }
    }

    pub fn terminate_step_tree(pid: Option<u32>, job: &mut Option<StepProcessTreeJob>) {
        if let Some(mut j) = job.take() {
            if j.terminate() {
                return;
            }
        }
        if let Some(p) = pid {
            let mut tk = std::process::Command::new("taskkill");
            tk.args(["/F", "/T", "/PID", &p.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            let _ = tk.status();
        }
    }

    #[cfg(test)]
    pub fn is_process_alive(pid: u32) -> bool {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) } != 0;
        unsafe { CloseHandle(handle) };
        ok && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
mod step_job {
    pub struct StepProcessTreeJob;

    impl StepProcessTreeJob {
        pub fn create_and_assign(_pid: u32) -> Option<Self> {
            None
        }
    }

    pub fn terminate_step_tree(_pid: Option<u32>, _job: &mut Option<StepProcessTreeJob>) {}
}

/// Format execution outcomes as a compact incremental feedback prompt for Gemini.
pub fn format_exec_feedback(step: usize, backend: ExecBackend, outcomes: &[ExecOutcome]) -> String {
    let backend_label = match backend {
        ExecBackend::Pi => "pi 本地执行助手",
        ExecBackend::Shell => "本地 PowerShell",
    };
    let mut out = format!("[{backend_label}执行结果 - 第 {step} 步]\n");
    for (i, o) in outcomes.iter().enumerate() {
        out.push_str(&format!(
            "\n### 任务/命令 #{}\n```text\n{}\n```\n- exit_code: {}\n- timed_out: {}\n- duration_ms: {}\n",
            i + 1,
            o.command,
            o.exit_code,
            o.timed_out,
            o.duration_ms
        ));
        if !o.stdout.trim().is_empty() {
            out.push_str(&format!("- stdout:\n```text\n{}\n```\n", o.stdout.trim_end()));
        } else {
            out.push_str("- stdout: (empty)\n");
        }
        if !o.stderr.trim().is_empty() {
            out.push_str(&format!("- stderr:\n```text\n{}\n```\n", o.stderr.trim_end()));
        }
    }
    out.push_str(
        "\n请基于以上真实输出继续。如仍需本地操作请继续输出 `gemini-exec` 代码块；否则直接给出最终答复。",
    );
    out
}

fn which_pwsh_exists() -> bool {
    std::process::Command::new("pwsh")
        .arg("-Version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Preserve both head and tail when truncating oversized outputs so summaries & final errors survive.
fn truncate_middle(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= MAX_OUTPUT_CHARS {
        return normalized;
    }
    let head_len = MAX_OUTPUT_CHARS * 6 / 10;
    let tail_len = MAX_OUTPUT_CHARS - head_len;
    let omitted = chars.len() - MAX_OUTPUT_CHARS;
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head}\n\n...[{omitted} chars omitted]...\n\n{tail}")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pi_cmd_wrapper_timeout_terminates_descendant_process_tree() {
        let dir = std::env::temp_dir().join(format!(
            "gb-exec-proxy-timeout-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let shim_cmd = dir.join("fake_pi.cmd");

        // Simulates default Windows `pi.cmd` launched via `cmd /C`: spawns a detached long-lived
        // descendant process, records its PID, and hangs until `run_child_with_timeout` expires.
        let script = format!(
            "@echo off\r\npowershell -NoProfile -NonInteractive -Command \"$p = Start-Process -FilePath 'cmd.exe' -ArgumentList '/C ping -n 30 127.0.0.1 >nul' -WindowStyle Hidden -PassThru; Set-Content -Path '{}' -Value $p.Id; Start-Sleep -Seconds 30\"\r\n",
            pid_file.display()
        );
        std::fs::write(&shim_cmd, script).unwrap();

        let cfg = ExecConfig {
            backend: ExecBackend::Pi,
            pi_cmd: shim_cmd.to_string_lossy().to_string(),
            pi_args: Vec::new(),
            timeout_secs: 3,
        };

        let outcome = execute_local_step("simulate hung pi", &dir, &cfg).await;
        assert!(outcome.timed_out, "step must report timed_out=true");
        assert_eq!(outcome.exit_code, 124, "timed-out step must return exit 124");

        let pid_text = std::fs::read_to_string(&pid_file)
            .expect("fake_pi.cmd should have written grandchild PID before timeout");
        let grandchild_pid: u32 = pid_text.trim().parse().expect("valid grandchild PID");

        let mut dead = false;
        for _ in 0..30 {
            if !step_job::is_process_alive(grandchild_pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            dead,
            "descendant process (PID {grandchild_pid}) spawned by timed-out `cmd /C` pi wrapper MUST be terminated"
        );
    }
}
