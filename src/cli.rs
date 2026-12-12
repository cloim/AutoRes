//! Terminal commands: `autoresume`, `autoreset`, the in-TUI `auto-resume`, and the background poll.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use serde_json::Value;

use crate::codex::{RealConnector, codex_executable};
use crate::reset::{
    self, account_label, codex_accounts, pick_account, read_reset_credits, reset_label,
};
use crate::store::{self, JOB_COLUMNS, Job};
use crate::util::{local_time, log_to_file, now, parse_reset_time, socket_dir, state_dir};
use crate::{antigravity, install, launch, watch};

#[derive(Parser)]
#[command(
    name = "autores",
    version,
    about = "Codex와 Antigravity CLI 세션을 사용 한도 복원 후 자동으로 이어 주고, Codex 리셋권을 예약 사용합니다."
)]
pub struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 자동 재개 감시 대화 목록, `on <번호>`, `off <번호>` (autoresume)
    Resume {
        #[arg(value_name = "on|off 번호")]
        args: Vec<String>,
    },
    /// 리셋권 목록, `<시각>` 예약, `cancel <번호>` 취소 (autoreset)
    Reset {
        #[arg(value_name = "시각|cancel 번호")]
        args: Vec<String>,
        /// 계정 이름(codex, orca:<ID 앞자리>) 또는 Codex 계정 폴더
        #[arg(long)]
        account: Option<String>,
    },
    /// Codex TUI 안의 `auto-resume`: 현재 대화 켜기(기본), status, cancel
    Tui {
        #[arg(default_value = "arm", value_parser = ["arm", "status", "cancel"])]
        action: String,
    },
    /// 대화형 Codex를 자동 재개 대상으로 실행
    Launch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// 감시와 리셋 예약을 한 번 처리 (작업 스케줄러가 1분마다 실행)
    Poll,
    /// Antigravity CLI Stop 훅
    AntigravityHook,
    /// 현재 사용자에게 설치
    Install {
        /// PowerShell의 codex 명령을 감싸지 않음
        #[arg(long)]
        no_codex_wrapper: bool,
        /// Antigravity Stop 훅을 등록하지 않음
        #[arg(long)]
        no_antigravity: bool,
    },
    /// 감시 작업, 셸 명령과 훅 제거
    Uninstall,
}

pub fn main_with_args(args: Vec<String>) -> i32 {
    // Orca's Codex command setting runs this copy directly with Codex's own arguments.
    let program = args
        .first()
        .map(PathBuf::from)
        .and_then(|path| path.file_stem().map(|s| s.to_string_lossy().to_lowercase()));
    if program.as_deref() == Some("autores-codex") {
        return report(launch::launch_codex(&args[1..]));
    }
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return error.exit_code();
        }
    };
    let result = match cli.command {
        Commands::Resume { args } => resume_command(&args).map(|()| 0),
        Commands::Reset { args, account } => reset_command(&args, account.as_deref()).map(|()| 0),
        Commands::Tui { action } => tui_command(&action).map(|()| 0),
        Commands::Launch { args } => {
            let args = if args.first().is_some_and(|first| first == "--") {
                &args[1..]
            } else {
                &args[..]
            };
            launch::launch_codex(args)
        }
        Commands::Poll => poll_main().map(|()| 0),
        Commands::AntigravityHook => {
            antigravity::hook_main();
            Ok(0)
        }
        Commands::Install {
            no_codex_wrapper,
            no_antigravity,
        } => install::install(&install::Options {
            codex_wrapper: !no_codex_wrapper,
            antigravity: !no_antigravity,
        })
        .map(|()| 0),
        Commands::Uninstall => install::uninstall().map(|()| 0),
    };
    report(result)
}

fn report(result: Result<i32>) -> i32 {
    result.unwrap_or_else(|error| {
        eprintln!("autores: {error}");
        1
    })
}

fn job_label(phase: &str) -> &str {
    match phase {
        "armed" => "등록됨. 한도 오류를 기다리는 중입니다.",
        "waiting" => "사용 한도 복원을 기다리는 중입니다.",
        "waiting_connection" => {
            "사용 한도가 복원됐습니다. 이 대화가 공유 App Server에 연결되기를 기다립니다."
        }
        "sending" => "메시지 전송 여부를 확인하는 중입니다.",
        "queued" => "재개 요청이 수락됐습니다. 새 턴 기록을 확인하는 중입니다.",
        "uncertain" => "재개 메시지 전달 여부를 확인하는 중입니다.",
        "account_changed" => "ChatGPT 계정이 변경되어 자동 재개를 중지했습니다.",
        "resumed" => "같은 대화에서 재개 턴을 확인했습니다.",
        "cancelled" => "자동 재개 꺼짐",
        "skipped" => "감시 대상에서 제외됨",
        other => other,
    }
}

fn number(text: &str) -> Option<i64> {
    text.trim_start_matches('#').parse().ok()
}

fn job_project(job: &Job) -> String {
    let first = std::fs::File::open(&job.rollout).ok().and_then(|file| {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(file), &mut line)
            .ok()
            .map(|_| line)
    });
    first
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .and_then(|header| {
            header
                .pointer("/payload/cwd")
                .and_then(Value::as_str)
                .map(PathBuf::from)
        })
        .and_then(|cwd| {
            cwd.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "?".to_string())
}

pub fn resume_command(args: &[String]) -> Result<()> {
    let db = store::connect(&state_dir())?;
    if !args.is_empty() {
        let (Some(action), Some(id), 2) = (
            args.first(),
            args.get(1).and_then(|text| number(text)),
            args.len(),
        ) else {
            bail!("autoresume on <번호> 또는 autoresume off <번호> 형식으로 입력하세요.");
        };
        let enabled = match action.as_str() {
            "on" => true,
            "off" => false,
            _ => bail!("autoresume on <번호> 또는 autoresume off <번호> 형식으로 입력하세요."),
        };
        let (verb, done) = if enabled {
            ("켤", "켰")
        } else {
            ("끌", "껐")
        };
        if watch::set_enabled(&db, id, enabled)? {
            println!("#{id} 대화의 자동 재개를 {done}습니다.");
        } else {
            println!("#{id}은 {verb} 수 있는 대화가 아닙니다.");
        }
        return Ok(());
    }
    let accounts = codex_accounts();
    let mut statement = db.prepare(&format!(
        "SELECT {JOB_COLUMNS} FROM jobs ORDER BY armed_at DESC"
    ))?;
    let jobs: Vec<Job> = statement
        .query_map([], Job::from_row)?
        .collect::<rusqlite::Result<_>>()?;
    if jobs.is_empty() {
        println!("감시 중인 대화가 없습니다. codex로 연 대화형 세션을 자동으로 등록합니다.");
    }
    let current = now();
    for job in &jobs {
        let check = if job.is_live() && job.next_check > current {
            format!(" | 다음 확인 {}", local_time(job.next_check))
        } else {
            String::new()
        };
        println!(
            "#{} {} | {}{check} | {} | {}",
            job.rowid,
            job_project(job),
            job_label(&job.phase),
            account_label(&job.home, &accounts),
            &job.thread[..job.thread.len().min(8)]
        );
    }
    Ok(())
}

fn print_credits(credits: Option<&[Value]>, due_at: Option<i64>) {
    match credits {
        None => println!("  리셋권 상세 정보를 받지 못했습니다."),
        Some([]) => println!("  사용 가능한 리셋권 없음"),
        Some(credits) => {
            for credit in credits {
                let expires = credit.get("expiresAt").and_then(Value::as_i64);
                let note = match (due_at, expires) {
                    (Some(due), Some(at)) if at <= due => " (예약 시각 전에 만료)",
                    _ => "",
                };
                println!(
                    "  - {} | 만료 {}{note}",
                    credit
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("리셋권"),
                    expires.map(local_time).unwrap_or_else(|| "없음".into())
                );
            }
        }
    }
}

pub fn reset_command(args: &[String], account: Option<&str>) -> Result<()> {
    let db = store::connect(&state_dir())?;
    let current = now();
    if args.first().is_some_and(|first| first == "cancel") {
        let Some(id) = args
            .get(1)
            .and_then(|text| number(text))
            .filter(|_| args.len() == 2)
        else {
            bail!("cancel 뒤에 예약 번호를 입력하세요.");
        };
        if reset::cancel_reservation(&db, id, current)? {
            println!("#{id} 예약을 취소했습니다.");
        } else {
            println!("#{id}은 취소할 수 있는 대기 중 예약이 아닙니다.");
        }
        return Ok(());
    }
    let accounts = codex_accounts();
    let codex_home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
    let executable = codex_executable()?;
    if !args.is_empty() {
        let due_at = parse_reset_time(&args.join(" "), current)?;
        let mut counts = Vec::new();
        if account.is_none() && codex_home.is_none() {
            for (label, home) in &accounts {
                let count = read_reset_credits(&RealConnector, &executable, home, current)?
                    .map_or(0, |credits| credits.len());
                // The count table owns its labels for the account picker.
                counts.push((label.clone(), count));
            }
        }
        let home = pick_account(account, &accounts, &counts, codex_home.as_deref())?;
        let (id, credits) =
            reset::schedule_reset(&db, &RealConnector, &executable, &home, due_at, current)?;
        println!(
            "#{id} {}에 {} 계정의 리셋권 사용을 예약했습니다.",
            local_time(due_at),
            account_label(&home.to_string_lossy(), &accounts)
        );
        println!("만료가 가까운 순으로 사용합니다. 현재 리셋권:");
        print_credits(credits.as_deref(), Some(due_at));
        return Ok(());
    }
    let single;
    let selected: &[(String, PathBuf)] = match account {
        Some(selector) => {
            let home = pick_account(Some(selector), &accounts, &[], None)?;
            single = [(account_label(&home.to_string_lossy(), &accounts), home)];
            &single
        }
        None => &accounts,
    };
    println!("[리셋권]");
    for (label, home) in selected {
        println!("{label}");
        match read_reset_credits(&RealConnector, &executable, home, current) {
            Ok(credits) => print_credits(credits.as_deref(), None),
            Err(error) => println!("  조회 실패: {error}"),
        }
    }
    println!("\n[예약]");
    let reservations = reset::recent_reservations(&db, 20)?;
    if reservations.is_empty() {
        println!("등록된 예약이 없습니다.");
    }
    for row in reservations {
        let detail = row
            .detail
            .as_deref()
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        println!(
            "#{} {} {}{detail} | {}",
            row.id,
            local_time(row.due_at),
            reset_label(&row.phase),
            account_label(&row.home, &accounts)
        );
    }
    Ok(())
}

fn local_thread() -> Result<(String, PathBuf)> {
    let thread = std::env::var("CODEX_THREAD_ID")
        .ok()
        .and_then(|id| uuid::Uuid::parse_str(&id).ok());
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|home| home.exists());
    match (thread, home) {
        (Some(thread), Some(home)) => Ok((thread.to_string(), crate::util::resolve(&home))),
        _ => bail!("현재 TUI의 CODEX_THREAD_ID 또는 CODEX_HOME을 확인할 수 없습니다."),
    }
}

pub fn tui_command(action: &str) -> Result<()> {
    let db = store::connect(&state_dir())?;
    let (thread, home) = local_thread()?;
    let home_text = home.to_string_lossy();
    match action {
        "arm" => {
            if watch::arm(&db, &home, &thread)? {
                println!("현재 대화의 자동 재개를 켰습니다.");
            } else {
                println!("이미 등록된 대화입니다. 상태는 auto-resume status에서 확인하세요.");
            }
        }
        "cancel" => {
            watch::cancel(&db, &home_text, &thread)?;
            println!("현재 대화의 자동 재개를 껐습니다.");
        }
        _ => match store::find_job(&db, &home_text, &thread)? {
            None => println!("현재 대화는 다음 감시 주기에 자동으로 확인합니다."),
            Some(job) if job.phase == "skipped" => {
                println!("{}", job.detail.as_deref().unwrap_or_default())
            }
            Some(job) => println!("{}", job_label(&job.phase)),
        },
    }
    Ok(())
}

pub fn poll_main() -> Result<()> {
    let folder = state_dir();
    let sockets = socket_dir();
    let has_sockets = std::fs::read_dir(&sockets).is_ok_and(|mut entries| entries.next().is_some());
    if !folder.join("jobs.sqlite3").is_file() && !has_sockets {
        return Ok(());
    }
    log_to_file(folder.join("watcher.log"));
    let db = store::connect(&folder)?;
    watch::poll(&db, now(), &RealConnector, &sockets)
}
