//! Per-user Windows installation: binaries, the one-minute watcher task, shell commands and the Antigravity hook.

use std::io::{ErrorKind, Write};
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
fn profile_paths() -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for shell in ["pwsh.exe", "powershell.exe"] {
        let mut command = Command::new(shell);
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); $PROFILE.CurrentUserAllHosts",
        ]);
        let output = match no_window(&mut command).output() {
            Ok(output) => output,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("{shell} 실행에 실패했습니다"));
            }
        };
        let path = std::str::from_utf8(&output.stdout)?.trim();
        if !output.status.success() || path.is_empty() {
            bail!("{shell}의 PowerShell 프로필 경로를 확인할 수 없습니다.");
        }
        let path = PathBuf::from(path);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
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
        Some(block) if before.is_empty() => format!("{block}\r\n"),
        Some(block) if before.ends_with('\n') => format!("{before}\r\n{block}\r\n"),
        Some(block) => format!("{before}\r\n\r\n{block}\r\n"),
        // Also drop the blank separator line added on install, so cycles do not grow the file.
        None if after.is_empty() => before
            .strip_suffix("\r\n")
            .or_else(|| before.strip_suffix('\n'))
            .filter(|rest| rest.is_empty() || rest.ends_with('\n'))
            .unwrap_or(before)
            .to_string(),
        None => format!("{before}{after}"),
    })
}

/// Edit the target of a symbolic link (e.g. dotfiles) rather than replacing the link.
fn resolve_link(path: &Path) -> Result<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path)
            .with_context(|| format!("링크 대상을 찾을 수 없습니다: {}", path.display())),
        _ => Ok(path.to_path_buf()),
    }
}

/// Only a missing file may be treated as empty.
fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    let context = || format!("{}을 읽을 수 없습니다", path.display());
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            bail!("일반 설정 파일이 아닙니다: {}", path.display())
        }
        Ok(_) => Ok(Some(std::fs::read(path).with_context(context)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(context),
    }
}

const UNSUPPORTED_ENCODING: &str = "UTF-8 또는 UTF-16 형식이 아닙니다. CP949 같은 ANSI 인코딩이라면 \
메모장에서 인코딩을 'UTF-8(BOM)'으로 바꿔 저장한 뒤 다시 실행하세요.";

#[derive(Clone, Copy, Debug)]
enum ProfileEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

impl ProfileEncoding {
    fn decode(bytes: &[u8]) -> Result<(Self, String)> {
        let (encoding, text) = if let Some(body) = bytes.strip_prefix(&[0xff, 0xfe]) {
            (Self::Utf16Le, Self::decode_utf16(body, u16::from_le_bytes)?)
        } else if let Some(body) = bytes.strip_prefix(&[0xfe, 0xff]) {
            (Self::Utf16Be, Self::decode_utf16(body, u16::from_be_bytes)?)
        } else if let Some(body) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
            let text = std::str::from_utf8(body)
                .ok()
                .context(UNSUPPORTED_ENCODING)?;
            (Self::Utf8Bom, text.to_owned())
        } else {
            let text = std::str::from_utf8(bytes)
                .ok()
                .context(UNSUPPORTED_ENCODING)?;
            (Self::Utf8, text.to_owned())
        };
        if text.contains('\0') {
            bail!(UNSUPPORTED_ENCODING);
        }
        Ok((encoding, text))
    }

    fn decode_utf16(bytes: &[u8], decode: fn([u8; 2]) -> u16) -> Result<String> {
        let (units, rest) = bytes.as_chunks::<2>();
        if !rest.is_empty() {
            bail!(UNSUPPORTED_ENCODING);
        }
        let units: Vec<_> = units.iter().map(|&pair| decode(pair)).collect();
        String::from_utf16(&units)
            .ok()
            .context(UNSUPPORTED_ENCODING)
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            Self::Utf8Bom => [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
            Self::Utf16Le => [0xff, 0xfe]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
                .collect(),
            Self::Utf16Be => [0xfe, 0xff]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
                .collect(),
        }
    }
}

struct FileEdit {
    /// Where the bytes are written: `shown`, or its link target.
    path: PathBuf,
    /// The path as the user knows it, for messages.
    shown: PathBuf,
    original: Option<Vec<u8>>,
    updated: Vec<u8>,
}

impl FileEdit {
    /// Refuse a read-only file up front, rather than failing after other files changed.
    fn new(
        path: PathBuf,
        shown: PathBuf,
        original: Option<Vec<u8>>,
        updated: Vec<u8>,
    ) -> Result<Self> {
        if original.is_some() && std::fs::metadata(&path)?.permissions().readonly() {
            bail!(
                "읽기 전용 파일이라 변경할 수 없습니다. 읽기 전용 속성을 해제한 뒤 다시 실행하세요: {}",
                shown.display()
            );
        }
        Ok(Self {
            path,
            shown,
            original,
            updated,
        })
    }

    fn apply(self) -> Result<PathBuf> {
        let Self {
            path,
            shown,
            original,
            updated,
        } = self;
        let folder = path.parent().context("설정 파일 폴더를 알 수 없습니다.")?;
        std::fs::create_dir_all(folder)?;
        let temporary = folder.join(format!(".autores-{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let result = (|| -> Result<()> {
            file.write_all(&updated)?;
            if original.is_some() {
                file.set_permissions(std::fs::metadata(&path)?.permissions())?;
            }
            file.sync_all()?;
            drop(file);
            if read_optional(&path)? != original {
                bail!("설정 파일이 수정 중에 바뀌었습니다: {}", path.display());
            }
            std::fs::rename(&temporary, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.with_context(|| format!("{}을 변경할 수 없습니다", shown.display()))?;
        Ok(shown)
    }
}

fn prepare_profiles(paths: Vec<PathBuf>, block: Option<&str>) -> Result<Vec<FileEdit>> {
    let mut edits = Vec::new();
    for shown in paths {
        let path = resolve_link(&shown)?;
        let original = read_optional(&path)?;
        let (encoding, current) = match &original {
            Some(bytes) => ProfileEncoding::decode(bytes)
                .with_context(|| format!("{}의 기존 내용을 해석할 수 없습니다", shown.display()))?,
            // A BOM also lets Windows PowerShell 5.1 read non-ASCII paths in new profiles.
            None => (ProfileEncoding::Utf8Bom, String::new()),
        };
        let updated =
            update_profile_text(&current, block).with_context(|| shown.display().to_string())?;
        if updated != current {
            edits.push(FileEdit::new(
                path,
                shown,
                original,
                encoding.encode(&updated),
            )?);
        }
    }
    Ok(edits)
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

/// Validate the existing hook file before performing any install/uninstall writes.
fn prepare_hooks(shown: PathBuf, hook: Option<Value>) -> Result<Option<FileEdit>> {
    let path = resolve_link(&shown)?;
    let original = read_optional(&path)?;
    let mut config: Map<String, Value> = match &original {
        Some(bytes) => match serde_json::from_slice(bytes)
            .with_context(|| format!("{}을 해석할 수 없습니다", shown.display()))?
        {
            Value::Object(fields) => fields,
            _ => bail!("{}의 최상위가 JSON 객체가 아닙니다.", shown.display()),
        },
        None => Map::new(),
    };
    match hook {
        Some(hook) if config.get(HOOK_NAME) == Some(&hook) => return Ok(None),
        Some(hook) => {
            config.insert(HOOK_NAME.to_string(), hook);
        }
        None if config.remove(HOOK_NAME).is_none() => return Ok(None),
        None => {}
    }
    let updated = (serde_json::to_string_pretty(&Value::Object(config))? + "\n").into_bytes();
    FileEdit::new(path, shown, original, updated).map(Some)
}

pub fn install(options: &Options) -> Result<()> {
    if !cfg!(windows) {
        bail!("현재 설치는 Windows만 지원합니다.");
    }
    let exe = install_dir()?.join("autores.exe");
    let profiles = prepare_profiles(
        profile_paths()?,
        Some(&profile_block(&exe, options.codex_wrapper)),
    )?;
    let hook = if options.antigravity && user_home().join(".gemini").is_dir() {
        prepare_hooks(
            hooks_path(),
            Some(json!({
                "enabled": true,
                "Stop": [{"type": "command", "command": hook_command(&exe), "timeout": HOOK_TIMEOUT}],
            })),
        )?
    } else {
        None
    };
    let folder = install_binaries()?;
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
    for profile in profiles {
        let profile = profile.apply()?;
        println!(
            "PowerShell 프로필에 autoresume, autoreset 명령을 추가했습니다: {}",
            profile.display()
        );
    }
    if options.codex_wrapper {
        println!("PowerShell의 codex 명령이 대화형 세션을 자동 재개 대상으로 엽니다.");
    }
    if let Some(hook) = hook {
        let path = hook.apply()?;
        println!("Antigravity Stop 훅을 등록했습니다: {}", path.display());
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
    let profiles = prepare_profiles(profile_paths()?, None)?;
    // Another program's broken hooks.json must not block removing AutoRes itself.
    let hook = prepare_hooks(hooks_path(), None).unwrap_or_else(|error| {
        eprintln!("경고: Antigravity 훅 파일을 확인할 수 없어 훅 제거를 건너뜁니다: {error:#}");
        None
    });
    powershell(UNREGISTER_SCRIPT, &[])?;
    println!("감시 작업 '{TASK_NAME}'을 제거했습니다.");
    for profile in profiles {
        let profile = profile.apply()?;
        println!(
            "프로필에서 AutoRes 블록을 제거했습니다: {}",
            profile.display()
        );
    }
    if let Some(hook) = hook {
        hook.apply()?;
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
            "Set-Alias ll ls\r\n"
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
    fn profile_install_and_uninstall_preserve_encoding_and_custom_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.ps1");
        let user_text = "# 기존 별칭\r\nSet-Alias ll Get-ChildItem\r\n";
        let block = profile_block(Path::new(r"C:\도구\autores.exe"), false);
        for encoding in [
            ProfileEncoding::Utf16Le,
            ProfileEncoding::Utf16Be,
            ProfileEncoding::Utf8Bom,
            ProfileEncoding::Utf8,
        ] {
            std::fs::write(&path, encoding.encode(user_text)).unwrap();
            let mut edits = prepare_profiles(vec![path.clone()], Some(&block)).unwrap();
            edits.pop().unwrap().apply().unwrap();
            assert_eq!(
                std::fs::read(&path).unwrap(),
                encoding.encode(&format!("{user_text}\r\n{block}\r\n"))
            );
            assert!(
                prepare_profiles(vec![path.clone()], Some(&block))
                    .unwrap()
                    .is_empty()
            );
            let mut edits = prepare_profiles(vec![path.clone()], None).unwrap();
            edits.pop().unwrap().apply().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), encoding.encode(user_text));
        }
    }

    #[test]
    fn malformed_profile_stops_preflight_without_writing_any_profile() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.ps1");
        let bad = dir.path().join("bad.ps1");
        let first_bytes = b"Set-Alias ll Get-ChildItem\r\n";
        std::fs::write(&first, first_bytes).unwrap();
        for invalid in [&[0xff, 0xfe, 0x61][..], &[0x81, 0x82], &[0x61, 0x00]] {
            std::fs::write(&bad, invalid).unwrap();
            assert!(prepare_profiles(vec![first.clone(), bad.clone()], Some("test")).is_err());
            assert_eq!(std::fs::read(&bad).unwrap(), invalid);
            assert_eq!(std::fs::read(&first).unwrap(), first_bytes);
        }
        let unreadable_as_file = dir.path().join("directory.ps1");
        std::fs::create_dir(&unreadable_as_file).unwrap();
        assert!(prepare_profiles(vec![unreadable_as_file], Some("test")).is_err());
    }

    #[test]
    fn missing_profile_can_be_created_but_late_edits_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.ps1");
        let mut edits = prepare_profiles(vec![path.clone()], Some("test")).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, "new text").unwrap();
        assert!(edits.pop().unwrap().apply().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new text");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::remove_file(&path).unwrap();
        let mut edits = prepare_profiles(vec![path.clone()], Some("test")).unwrap();
        edits.pop().unwrap().apply().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"\xef\xbb\xbftest\r\n");
    }

    #[test]
    fn repeated_install_and_uninstall_restore_the_original_text() {
        let block = profile_block(Path::new(r"C:\autores.exe"), false);
        for original in ["", "a", "a\r\n", "a\n", "a\r\n\r\n", "a\r\n\r\n\r\n"] {
            let mut text = original.to_string();
            for _ in 0..3 {
                text = update_profile_text(&text, Some(&block)).unwrap();
                text = update_profile_text(&text, None).unwrap();
            }
            // A last line without a line break gets one; nothing else changes.
            let expected = match original {
                "a" => "a\r\n",
                other => other,
            };
            assert_eq!(text, expected, "{original:?}");
        }
        // A block the user placed between lines keeps the lines around it.
        let middle = format!("a\r\n{block}\r\nb\r\n");
        assert_eq!(update_profile_text(&middle, None).unwrap(), "a\r\nb\r\n");
    }

    #[test]
    fn ansi_profile_error_tells_how_to_fix_it() {
        // "가" in CP949.
        let error = ProfileEncoding::decode(&[0xb0, 0xa1])
            .unwrap_err()
            .to_string();
        assert!(error.contains("UTF-8(BOM)"), "{error}");
    }

    #[test]
    fn read_only_profile_is_refused_before_any_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.ps1");
        std::fs::write(&path, "a\r\n").unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions.clone()).unwrap();
        let error = prepare_profiles(vec![path.clone()], Some("test"))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("읽기 전용"), "{error}");
        // Nothing to change: a read-only profile without our block is fine.
        assert!(
            prepare_profiles(vec![path.clone()], None)
                .unwrap()
                .is_empty()
        );
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&path, permissions).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn linked_profile_edits_the_target_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles.ps1");
        let link = dir.path().join("profile.ps1");
        std::fs::write(&target, "a\r\n").unwrap();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link);
        if linked.is_err() {
            // Windows without Developer Mode cannot create symbolic links.
            return;
        }
        let mut edits = prepare_profiles(vec![link.clone()], Some("test")).unwrap();
        assert_eq!(edits.pop().unwrap().apply().unwrap(), link);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"a\r\n\r\ntest\r\n");
    }

    #[test]
    fn malformed_hook_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let invalid = b"{\xff";
        std::fs::write(&path, invalid).unwrap();
        assert!(prepare_hooks(path.clone(), Some(json!({"enabled": true}))).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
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
