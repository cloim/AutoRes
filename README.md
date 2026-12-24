# AutoRes

Codex CLI와 Antigravity CLI 세션이 사용 한도에 걸려 멈추면, 한도가 복원되는 즉시 같은 대화를 이어서 진행시킵니다. Codex 사용 한도 리셋권을 원하는 시각에 만료가 가까운 순으로 사용하도록 예약할 수도 있습니다.

> **English summary.** AutoRes resumes interrupted Codex CLI and Antigravity CLI turns as soon as their usage limits recover, and redeems Codex rate-limit reset credits at a scheduled time, nearest expiry first. Windows only for now; command output is in Korean.

## 기능

| 기능 | 설명 |
|---|---|
| Codex 자동 재개 | 대화형 Codex TUI를 탭 전용 App Server 소켓과 함께 실행하고, 1분마다 한도 오류로 끝난 턴을 찾아 한도가 복원되면 같은 대화에 재개 메시지를 한 번 보냅니다. |
| Codex 리셋권 예약 | 지정 시각에 사용 가능한 리셋권 중 만료가 가장 가까운 것을 사용합니다. 리셋 후 같은 계정에서 기다리던 대화를 바로 재개합니다. |
| Antigravity 자동 재개 | Antigravity CLI의 `Stop` 훅에서 한도 오류에 적힌 복원 시각까지 기다린 뒤 같은 실행을 이어 갑니다. |

## 요구 사항

- Windows 10 이상, Windows PowerShell 5.1 또는 PowerShell 7
- ChatGPT 계정으로 로그인한 [Codex CLI](https://github.com/openai/codex)
- Antigravity 자동 재개를 쓰려면 Antigravity CLI(`agy`)

## 설치

[Releases](../../releases)에서 `AutoRes-Setup-<버전>.exe`를 내려받아 실행하고 **설치**를 누르면 끝입니다. 관리자 권한은 필요하지 않습니다. 설치가 끝난 뒤 새로 연 터미널 창부터 바로 사용할 수 있습니다.

> 코드 서명이 없어 Windows SmartScreen이 경고할 수 있습니다. **추가 정보 → 실행**을 누르세요. 내려받은 파일은 함께 올린 `.sha256` 값과 비교해 확인할 수 있습니다.

설치 프로그램은 현재 사용자 범위에서 다음을 처리합니다.

- 실행 파일을 `%LOCALAPPDATA%\Programs\AutoRes`에 복사합니다.
- 1분마다 실행되는 작업 스케줄러 작업 `AutoRes`를 등록합니다. 창 없이 `autoresw.exe poll`을 실행합니다.
- 상태 폴더 `%LOCALAPPDATA%\AutoRes`를 만들고, Codex가 요구하는 대로 소켓 폴더를 현재 사용자 전용으로 설정합니다.
- PowerShell 프로필에 `autoresume`, `autoreset`, `codex` 명령을 추가합니다. 기존 내용과 인코딩(UTF-8, UTF-16)은 그대로 둡니다. CP949 같은 ANSI 인코딩 프로필이면 아무것도 바꾸지 않고 멈추므로, 메모장에서 'UTF-8(BOM)'으로 다시 저장한 뒤 설치하세요.
- Antigravity `Stop` 훅 등록은 설치와 재설치에서 기본 해제되어 있습니다. Orca 밖에서 Antigravity CLI를 직접 실행한다면 설치 화면에서 이 옵션을 선택하세요. `~/.gemini`가 있으면 `~/.gemini/config/hooks.json`에 훅을 등록합니다.

새 버전도 같은 방법으로 덮어 설치합니다. 제거는 **설정 → 앱**에서 AutoRes를 제거하면 됩니다. 상태 폴더 `%LOCALAPPDATA%\AutoRes`는 남겨 두므로 필요 없으면 직접 지우세요.

### zip으로 설치

`autores-<버전>-x86_64-pc-windows-msvc.zip`을 풀고 그 폴더에서 `.\autores.exe install`을 실행하세요. 이 명령은 `~/.gemini`가 있으면 기본으로 Antigravity 훅을 등록합니다. `codex`를 감싸지 않으려면 `--no-codex-wrapper`, Antigravity 훅을 건너뛰려면 `--no-antigravity`를 붙이세요. 이 방식의 제거는 `autores uninstall`이며, 실행 파일과 상태 폴더는 직접 지워야 합니다.

## 사용법

### 자동 재개

설치 후 PowerShell에서 평소처럼 `codex`를 실행하면 대화형 세션이 자동으로 감시 대상이 됩니다. `codex exec`처럼 TUI를 열지 않는 명령은 그대로 실행됩니다.

| 명령 | 동작 |
|---|---|
| `autoresume` | 감시 중인 대화 목록(번호, 프로젝트, 상태, 계정) |
| `autoresume off <번호>` | 해당 대화의 자동 재개 끄기 |
| `autoresume on <번호>` | 다시 켜기. 아직 복원을 기다리는 실패 턴도 이어서 재개 |

Codex TUI 안에서는 `! auto-resume status`, `! auto-resume cancel`, `! auto-resume`(다시 켜기)으로 현재 대화만 관리할 수 있습니다.

Orca에서 Codex 탭을 열 때는 **Agents → Codex → Command**에 `%LOCALAPPDATA%\Programs\AutoRes\autores-codex.exe`의 절대 경로를 지정하세요.

### 리셋권 예약

| 명령 | 동작 |
|---|---|
| `autoreset` | 계정별 사용 가능한 리셋권과 만료 시각, 최근 예약 20건 |
| `autoreset 07:00` | 다음에 오는 07:00에 리셋권 사용 예약 |
| `autoreset 2026-12-20 09:00` | 날짜와 시각을 지정해 예약 |
| `autoreset cancel <번호>` | 대기 중인 예약 취소 |

- 계정은 `--account codex` 또는 `--account orca:<계정 ID 앞자리>`로 지정합니다. 생략하면 Codex TUI 안에서는 현재 계정, 그 밖에서는 리셋권을 가진 계정이 하나일 때 그 계정을 사용합니다.
- 예약 시각에는 한도 상태와 관계없이 사용 가능한 리셋권 중 만료가 가장 가까운 것을 사용합니다. 서버가 초기화할 한도가 없다고 응답하면 리셋권은 소모되지 않습니다.
- PC가 꺼져 예약 시각이 2시간 넘게 지났으면 사용하지 않습니다. 요청이 실패하면 같은 요청 키와 같은 리셋권으로 30분 동안 다시 시도하므로 두 장이 소모되지 않습니다.
- 예약할 때와 사용 직전에 ChatGPT 계정을 대조하고, 바뀌었으면 사용하지 않습니다.

### Antigravity 자동 재개

한도 오류에 `Resets in 4h53m52s`처럼 복원까지 남은 시간이 있으면 그 시간과 15초를 기다린 뒤 같은 실행을 이어 갑니다. 탭이나 창을 닫아 `agy.exe`가 종료되면 기다림도 끝납니다. 일반 PowerShell, Windows Terminal, Orca 등 어느 터미널에서 실행해도 동작합니다.

## 동작 방식

- `codex` 대화형 실행은 `codex app-server --listen unix://…`를 탭마다 띄우고 TUI를 `--remote`로 연결합니다. 감시 작업은 그 소켓으로 열린 대화를 찾고, 마지막 턴이 `usageLimitExceeded`로 실패했는지 확인합니다.
- 한도 복원 여부는 `account/rateLimits/read`로 확인하고, 실패한 턴마다 재개 요청은 한 번만 보냅니다. 전달 결과가 불확실하면 중복을 막기 위해 다시 보내지 않습니다.
- 경고와 오류는 `%LOCALAPPDATA%\AutoRes\watcher.log`에 남깁니다.

## 개발

```powershell
cargo test
cargo test --test live_codex -- --ignored   # 로그인된 Codex CLI가 필요
cargo build --release
# 설치 파일: Inno Setup 6 필요, dist\AutoRes-Setup-<버전>.exe 생성
iscc /DAppVersion=0.1.1 installer\autores.iss
```

`AUTORES_STATE_DIR`로 상태 폴더를, `AUTORES_CODEX`로 Codex 실행 파일 경로를 바꿀 수 있습니다.

## 라이선스

[Apache License 2.0](LICENSE)
