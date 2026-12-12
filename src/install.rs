//! Per-user Windows installation: binaries, the one-minute watcher task, shell commands and the Antigravity hook.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::codex::no_window;
use crate::util::{APP_NAME, socket_dir, user_home};

const TASK_NAME: &str = "AutoRes";
const BEGIN: &str = "# BEGIN AutoRes";
const END: &str = "# END AutoRes";
const HOOK_NAME: &str = "autores";
const HOOK_TIMEOUT: u64 = 605_000;

pub struct Options {
    pub codex_wrapper: bool,
    pub antigravity: bool,
}

fn install_dir() -> Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA가 설정되지 않았습니다.")?;
    Ok(PathBuf::from(local).join("Programs").join(APP_NAME))
}

fn quote_ps(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

/// Replace a binary that may be running (the watcher task) by moving the old file aside first.
fn copy_replacing(source: &Path, target: &Path) -> Result<()> {
    if source == target {
        return Ok(());
    }
    if target.exists() && std::fs::remove_file(target).is_err() {
        let aside = target.with_extension(format!("old-{}", uuid::Uuid::new_v4().simple()));
        std::fs::rename(target, &aside)
            .with_context(|| format!("{}을 교체할 수 없습니다", target.display()))?;
    }
    std::fs::copy(source, target)
        .with_context(|| format!("{}을 복사할 수 없습니다", target.display()))?;
    Ok(())
}

fn remove_stale_copies(folder: &Path) {
    let entries =
        std::fs::read_dir(folder).map(|entries| entries.filter_map(Result::ok).collect::<Vec<_>>());
    for entry in entries.unwrap_or_default() {
        if entry.file_name().to_string_lossy().contains(".old-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn install_binaries() -> Result<PathBuf> {
    let current = std::env::current_exe().context("현재 실행 파일 경로를 알 수 없습니다.")?;
    let source = current
        .parent()
        .context("실행 파일 폴더를 알 수 없습니다.")?;
    let poller = source.join("autoresw.exe");
    if !poller.is_file() {
        bail!(
            "autoresw.exe가 autores.exe와 같은 폴더에 있어야 합니다: {}",
            source.display()
        );
    }
    let folder = install_dir()?;
    std::fs::create_dir_all(&folder)?;
    remove_stale_copies(&folder);
    copy_replacing(&current, &folder.join("autores.exe"))?;
    copy_replacing(&poller, &folder.join("autoresw.exe"))?;
    // Orca's Codex command setting takes one executable; this copy runs `autores launch --`.
    copy_replacing(&current, &folder.join("autores-codex.exe"))?;
    Ok(folder)
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = chunk.iter().enumerate().fold(0u32, |acc, (index, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * index))
        });
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(
                    TABLE[((triple >> (18 - 6 * index)) & 0x3f) as usize],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Run a script in Windows PowerShell, which every supported Windows has.
fn powershell(script: &str, env: &[(&str, &Path)]) -> Result<()> {
    let encoded: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &base64(&encoded),
    ]);
    for (name, value) in env {
        command.env(name, value);
    }
    let output = no_window(&mut command)
        .output()
        .context("powershell.exe를 실행할 수 없습니다.")?;
    if !output.status.success() {
        bail!(
            "PowerShell 작업 실패: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

const TASK_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
$folder = $env:AUTORES_SOCKETS
if (-not (Test-Path -LiteralPath $folder)) { [void](New-Item -ItemType Directory -Path $folder) }
$directory = Get-Item -LiteralPath $folder
if (-not $directory.PSIsContainer -or ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw "The Codex control socket path must be a local directory: $folder"
}
$acl = New-Object System.Security.AccessControl.DirectorySecurity
$acl.SetOwner($identity.User)
$acl.SetAccessRuleProtection($true, $false)
$acl.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule(
    $identity.User, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')))
$directory.SetAccessControl($acl)

$principal = New-ScheduledTaskPrincipal -UserId $identity.User.Value -LogonType Interactive -RunLevel Limited
$trigger = New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(1) -RepetitionInterval (New-TimeSpan -Minutes 1)
$action = New-ScheduledTaskAction -Execute $env:AUTORES_POLLER -Argument 'poll' -WorkingDirectory (Split-Path -Parent $env:AUTORES_POLLER)
$settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit (New-TimeSpan -Minutes 3) `
    -StartWhenAvailable -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -Hidden
$task = New-ScheduledTask -Action $action -Trigger $trigger -Principal $principal -Settings $settings `
    -Description 'AutoRes: resumes Codex sessions after usage limits and redeems scheduled reset credits.'
Register-ScheduledTask -TaskName 'AutoRes' -TaskPath '\' -InputObject $task -Force | Out-Null
"#;

const UNREGISTER_SCRIPT: &str = r#"
$task = Get-ScheduledTask -TaskName 'AutoRes' -TaskPath '\' -ErrorAction SilentlyContinue
if ($task) { Unregister-ScheduledTask -TaskName 'AutoRes' -TaskPath '\' -Confirm:$false }
"#;

/// `CurrentUserAllHosts` profiles of the PowerShell editions installed here.
fn profile_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for shell in ["pwsh.exe", "powershell.exe"] {
        let mut command = Command::new(shell);
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$PROFILE.CurrentUserAllHosts",
        ]);
        let Ok(output) = no_window(&mut command).output() else {
            continue;
        };
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !path.is_empty() && !paths.contains(&PathBuf::from(&path)) {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

pub fn profile_block(exe: &Path, codex_wrapper: bool) -> String {
    let exe = quote_ps(exe);
    let mut lines = vec![
        BEGIN.to_string(),
        format!("function global:autoresume {{ & {exe} resume @args }}"),
        format!("function global:autoreset {{ & {exe} reset @args }}"),
    ];
    if codex_wrapper {
        lines.push(format!(
            "function global:codex {{ & {exe} launch -- @args }}"
        ));
    }
    lines.extend([
        "if ($env:CODEX_HOME -and $env:CODEX_THREAD_ID) {".to_string(),
        format!("    function global:auto-resume {{ & {exe} tui @args }}"),
        "}".to_string(),
        END.to_string(),
    ]);
    lines.join("\r\n")
}

/// Replace our marked block, append it, or remove it (`block = None`).
pub fn update_profile_text(text: &str, block: Option<&str>) -> Result<String> {
    let begins = text.matches(BEGIN).count();
    let ends = text.matches(END).count();
    if begins > 1 || begins != ends {
        bail!("프로필의 AutoRes 블록을 직접 확인해야 합니다.");
    }
    let (before, after) = match (text.find(BEGIN), text.find(END)) {
        (Some(start), Some(end)) if start < end => {
            let after = &text[end + END.len()..];
            (
                &text[..start],
                after
                    .strip_prefix("\r\n")
                    .or_else(|| after.strip_prefix('\n'))
                    .unwrap_or(after),
            )
        }
        (None, None) => (text, ""),
        _ => bail!("프로필의 AutoRes 블록을 직접 확인해야 합니다."),
    };
    Ok(match block {
        Some(block) if begins == 1 => format!("{before}{block}\r\n{after}"),
        Some(block) if before.trim().is_empty() => format!("{block}\r\n"),
        Some(block) => format!(
            "{}\r\n\r\n{block}\r\n",
            before.trim_end_matches(['\r', '\n'])
        ),
        None => format!("{before}{after}"),
    })
}

fn write_profiles(block: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for path in profile_paths() {
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if block.is_none() && !current.contains(BEGIN) {
            continue;
        }
        let updated =
            update_profile_text(&current, block).with_context(|| path.display().to_string())?;
        if updated != current {
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            std::fs::write(&path, updated)?;
        }
        written.push(path);
    }
    Ok(written)
}

fn hooks_path() -> PathBuf {
    user_home()
        .join(".gemini")
        .join("config")
        .join("hooks.json")
}

fn hook_command(exe: &Path) -> String {
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    format!(
        r#""{}" /d /v:off /s /c ""{}" antigravity-hook""#,
        system.join("System32").join("cmd.exe").display(),
        exe.display()
    )
}

/// Add or remove our Stop hook, failing if another program edits the file at the same time.
fn update_hooks(hook: Option<Value>) -> Result<bool> {
    let path = hooks_path();
    let original = std::fs::read_to_string(&path).ok();
    let mut config: Map<String, Value> = match &original {
        Some(text) => match serde_json::from_str(text)? {
            Value::Object(fields) => fields,
            _ => bail!("{}의 최상위가 JSON 객체가 아닙니다.", path.display()),
        },
        None => Map::new(),
    };
    match hook {
        Some(hook) if config.get(HOOK_NAME) == Some(&hook) => return Ok(false),
        Some(hook) => {
            config.insert(HOOK_NAME.to_string(), hook);
        }
        None if config.remove(HOOK_NAME).is_none() => return Ok(false),
        None => {}
    }
    let folder = path.parent().context("hooks.json 폴더를 알 수 없습니다.")?;
    std::fs::create_dir_all(folder)?;
    let temporary = folder.join(format!(".hooks-{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(
        &temporary,
        serde_json::to_string_pretty(&Value::Object(config))? + "\n",
    )?;
    if std::fs::read_to_string(&path).ok() != original {
        let _ = std::fs::remove_file(&temporary);
        bail!("hooks.json이 수정 중에 바뀌었습니다: {}", path.display());
    }
    std::fs::rename(&temporary, &path)?;
    Ok(true)
}

pub fn install(options: &Options) -> Result<()> {
    if !cfg!(windows) {
        bail!("현재 설치는 Windows만 지원합니다.");
    }
    let folder = install_binaries()?;
    let exe = folder.join("autores.exe");
    let sockets = socket_dir();
    std::fs::create_dir_all(sockets.parent().unwrap_or(&sockets))?;
    powershell(
        TASK_SCRIPT,
        &[
            ("AUTORES_SOCKETS", &sockets),
            ("AUTORES_POLLER", &folder.join("autoresw.exe")),
        ],
    )?;
    println!("설치 폴더: {}", folder.display());
    println!("감시 작업 '{TASK_NAME}'을 1분 주기로 등록했습니다.");
    for profile in write_profiles(Some(&profile_block(&exe, options.codex_wrapper)))? {
        println!(
            "PowerShell 프로필에 autoresume, autoreset 명령을 추가했습니다: {}",
            profile.display()
        );
    }
    if options.codex_wrapper {
        println!("PowerShell의 codex 명령이 대화형 세션을 자동 재개 대상으로 엽니다.");
    }
    if options.antigravity && user_home().join(".gemini").is_dir() {
        let hook = json!({
            "enabled": true,
            "Stop": [{"type": "command", "command": hook_command(&exe), "timeout": HOOK_TIMEOUT}],
        });
        update_hooks(Some(hook))?;
        println!(
            "Antigravity Stop 훅을 등록했습니다: {}",
            hooks_path().display()
        );
    }
    println!(
        "Orca에서는 Agents > Codex > Command를 다음 경로로 지정하세요: {}",
        folder.join("autores-codex.exe").display()
    );
    println!("새 PowerShell 창부터 명령을 사용할 수 있습니다.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if !cfg!(windows) {
        bail!("현재 설치는 Windows만 지원합니다.");
    }
    powershell(UNREGISTER_SCRIPT, &[])?;
    println!("감시 작업 '{TASK_NAME}'을 제거했습니다.");
    for profile in write_profiles(None)? {
        println!(
            "프로필에서 AutoRes 블록을 제거했습니다: {}",
            profile.display()
        );
    }
    if update_hooks(None)? {
        println!("Antigravity Stop 훅을 제거했습니다.");
    }
    println!(
        "실행 파일({})과 상태 폴더({})는 남겨 두었습니다. 필요 없으면 직접 지우세요.",
        install_dir()?.display(),
        crate::util::state_dir().display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_block_is_replaced_appended_and_removed() {
        let block = profile_block(Path::new(r"C:\Program's\autores.exe"), true);
        assert!(block.contains(r"& 'C:\Program''s\autores.exe' launch -- @args"));
        let appended = update_profile_text("Set-Alias ll ls\r\n", Some(&block)).unwrap();
        assert_eq!(appended, format!("Set-Alias ll ls\r\n\r\n{block}\r\n"));
        let other = profile_block(Path::new(r"D:\autores.exe"), false);
        let replaced = update_profile_text(&appended, Some(&other)).unwrap();
        assert_eq!(replaced, format!("Set-Alias ll ls\r\n\r\n{other}\r\n"));
        assert!(!replaced.contains("function global:codex"));
        assert_eq!(
            update_profile_text(&replaced, None).unwrap(),
            "Set-Alias ll ls\r\n\r\n"
        );
        assert_eq!(
            update_profile_text("", Some(&block)).unwrap(),
            format!("{block}\r\n")
        );
        assert!(
            update_profile_text(&format!("{BEGIN}\r\n{BEGIN}\r\n{END}"), Some(&block)).is_err()
        );
    }

    #[test]
    fn base64_matches_known_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }
}
