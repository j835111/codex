# ManageTask + Schedule 設計文件

- Status: Draft, approved by user, pending implementation plan
- Date: 2026-07-10
- Scope: `codex-rs` (core, tools, features, tui)

## 1. 背景與目標

Codex CLI 目前欠缺兩個能力,兩者都參考 Claude Code(`Bash` background + `TaskOutput`/`TaskStop`、`CronCreate`/`CronList`/`CronDelete`)與 Antigravity CLI(Task Manager 面板、`/schedule` 計時器)的既有設計:

1. **ManageTask**:讓 agent 能把 bash 命令丟到背景執行,稍後(甚至在目前 turn 已結束、session 已 idle 之後)把 exit code / 輸出主動回報到 session,而不需要 agent 自己輪詢才能得知。
2. **Schedule**:讓 agent 能設定一個一次性計時器,指定延遲時間後自動把一段 prompt 送入目前的 session,即使那時 session 已經 idle。

兩者都是 **agent 可自行呼叫的新工具**(function-calling tools),不是純使用者操作的 CLI/TUI 指令(雖然仍會有對應的 TUI 呈現供使用者觀察)。

### 1.1 需求澄清(與使用者確認過的決策)

| 決策點 | 結論 |
|---|---|
| 功能定位 | Agent 自己可呼叫的新工具,比照 Claude Code 的 Task/Cron 工具與 Antigravity CLI 的背景任務管理精神 |
| 完成/觸發後的回報方式 | **主動注入**:即使目前 session 是 idle,也會自動觸發新 turn,不需 agent 主動輪詢才能得知 |
| Schedule 的持久化範圍 | 僅存在於目前 process/session 記憶體中,process 結束即消失,不做跨程序(重開機、重啟 CLI)持久化 |
| 背景任務的安全政策 | 完全繼承現行 sandbox/approval 政策,「背景執行」不會讓原本需要批准的命令跳過批准 |
| 執行中查詢需求 | 需要提供主動查詢/窺視輸出的工具,不能只靠完成時的被動通知 |
| Schedule 是否需要重複性(cron) | 不需要,僅需一次性延遲(`delay_ms` + `prompt`),重複性排程列為未來可能擴充,不在本次範圍內 |

### 1.2 Non-goals

- 不做跨 process/跨機器重啟後仍存活的持久化排程(那是真正的 OS-level cron/daemon,複雜度高出一個量級,且與「僅 session 內存」的決策衝突)。
- 不新增獨立的 PTY/互動式終端機語意(ManageTask 的命令是「丟了就等結果」的批次語意,不是 `exec_command` 現有的互動式 `session_id` + `write_stdin` 語意)。
- 不在本次修改既有 `exec_command` / `unified_exec` 的工具 schema 或描述文字。

## 2. 現有架構調查結論

在設計前先確認過 codex-rs 的既有機制,避免重複造輪子:

- **工具分派管線**:`codex-rs/tools`(引擎無關的 `ToolSpec`/`ToolDefinition`/`ToolExecutor`)+ `codex-rs/core/src/tools/`(`ToolRegistry`、`ToolRouter`、`handlers/*.rs`)。新增內建工具的標準流程:寫 `*_spec.rs`(schema)+ 對應 handler 實作 `CoreToolRuntime`,在 `tools/spec_plan.rs::build_tool_router` 與 `tools/registry.rs` 註冊,並用 `Feature` gate。
- **`unified_exec`(`core/src/unified_exec/`)**:已經是一個成熟的背景進程管理器——`ProcessStore`、`spawn_exit_watcher`(進程結束時送 `EventMsg::ExecCommandEnd`)、`list_processes()`、`terminate_background_terminal()`,以及 TUI 的 `/ps`、`/stop`、`UnifiedExecFooter` 呈現。這是 ManageTask 的地基,但其語意是「互動式 PTY session,靠 `session_id`/`write_stdin` 輪詢」,與 ManageTask 想要的「單次背景批次任務,靠 `task_id` 查完成狀態」語意不完全一致,且目前的完成通知只在有 turn 在監聽時才有意義,不會主動喚醒已 idle 的 session。
- **`InterAgentCommunication` mailbox(`core/src/session/input_queue.rs`、`core/src/agent/control/execution.rs::op_starts_turn`)**:目前用於子 agent 完成時通知父 thread——`trigger_turn: true` 會在 thread idle 時直接開新 turn,`trigger_turn: false` 則靜靜排入 mailbox,等下一個 turn 開始時才附帶出現。這正是 ManageTask 與 Schedule 都需要的「背景工作完成 → 主動注入、必要時喚醒 idle session」機制,已在生產環境驗證過(子 agent 完成通知),可直接重用而不必發明新協定。
- **`sleep` 工具與 `TimeProvider`**:`core/src/tools/handlers/sleep.rs` 提供可注入的 `TimeProvider` trait 與 `tokio::select!` 對 `activity_rx` 監聽提早喚醒的模式,是計時器實作與測試的良好範例,但它會**阻塞目前 turn**,不適合直接拿來做 Schedule(Schedule 需要釋放目前 turn,獨立於 turn 之外之後觸發)。
- **`Feature` 註冊表(`codex-rs/features`)**:`Feature` enum + `FeatureSpec{ id, key, stage, default_enabled }`,新功能建議從 `Stage::UnderDevelopment` 開始。
- **AGENTS.md 規範**:盡量不要把新邏輯堆進 `core/`,優先放到新 crate 或既有非 core crate;所有注入到模型 context 的片段需在 `core/context` 實作 `ContextualUserFragment`;agent 邏輯變更需要 `core/suite` 整合測試;單次變更的 diff 建議控制在 ~800 行內(複雜邏輯 500 行內),過大應分階段。

結論:沒有找到跟 Schedule 完全對應的既有機制(需要新建);ManageTask 則有 `unified_exec` 這個 90% 現成的地基,加上 mailbox 喚醒機制,可以用「薄封裝」的方式組出來。

## 3. 架構總覽

兩個功能都是新的 tool family,走現有的工具分派管線;兩者都透過 `InterAgentCommunication{trigger_turn: true}` mailbox 機制把背景結果送回原始 thread;兩者都各自用獨立的 `Feature` key gate,起始於 `Stage::UnderDevelopment`,可各自獨立開關上線。

- **ManageTask**:薄封裝(facade)在既有 `UnifiedExecProcessManager` 之上(`tty=false`),只新增(a)乾淨、非 PTY 語意的工具 schema,(b)在既有 `spawn_exit_watcher` 上加一層 mailbox 喚醒裝飾器。
- **Schedule**:全新的小型 crate,持有自己的 `ScheduleStore`,用 `tokio::spawn` + 可注入的 `TimeProvider` 實作一次性延遲計時器,觸發時走同一條 mailbox 喚醒路徑。

## 4. ManageTask 設計

### 4.1 工具 schema(新檔 `core/src/tools/handlers/manage_task_spec.rs`)

| 工具 | 參數 | 回傳 |
|---|---|---|
| `manage_task_start` | `command: string`, `cwd?: string`, `timeout_ms?: number` | `{ task_id }` |
| `manage_task_list` | (無) | `[{ task_id, command, status: "running"\|"exited", started_at }]` |
| `manage_task_output` | `task_id: string`, `wait?: boolean` | `{ status, exit_code?, stdout, stderr, truncated }` |
| `manage_task_stop` | `task_id: string` | `{ stopped: boolean }` |

### 4.2 Handler(新檔 `core/src/tools/handlers/manage_task.rs`)

- `manage_task_start`:呼叫既有 `UnifiedExecProcessManager::spawn`(`tty=false`),沿用現有的 `ExecParams`/orchestrator/sandbox/approval 流程——「背景執行」完全不影響是否需要批准。回傳的 `process_id` 直接作為 `task_id`。
- `manage_task_list` / `manage_task_output`:讀既有 `list_processes()` 與 process 的輸出緩衝(唯讀窺視,不寫入 stdin)。
- `manage_task_stop`:呼叫既有 `terminate_background_terminal(process_id)`。
- **唯一新邏輯**:在既有 `spawn_exit_watcher` 上加一個 `WakePolicy` 裝飾器。進程結束時,除了照常送 `EventMsg::ExecCommandEnd`,額外送出 `Op::InterAgentCommunication{ trigger_turn: true, content: "背景任務 <task_id>(`<command>`)已結束,exit code = <N>。<截斷過的輸出摘要>" }` 回到發起該任務的 thread。
- 是否直接重用 `InterAgentCommunication`(其 `AgentPath` 語意原本是為多 agent 通訊設計)、或改為新增一個更輕量的專用 `Op` 變體,列為實作計畫階段的開放問題(見第 8 節)。

### 4.3 資源限制與 TUI

- 沿用 `unified_exec` 既有的 `MAX_UNIFIED_EXEC_PROCESSES = 64` 與輸出/逾時限制,不新增上限。
- Thread 結束時的孤兒 process 清理沿用既有 `Op::CleanBackgroundTerminals`,不需新程式碼。
- TUI:擴充既有 `/ps` 輸出與 `UnifiedExecFooter`,用前綴(如 `[task]`)區分 ManageTask 產生的項目與互動式 `exec_command` session,兩者共用同一個底層 process store。

## 5. Schedule 設計

### 5.1 工具 schema(新檔 `core/src/tools/handlers/schedule_spec.rs`)

| 工具 | 參數 | 回傳 |
|---|---|---|
| `schedule_prompt` | `delay_ms: number`, `prompt: string` | `{ schedule_id, fire_at }` |
| `schedule_list` | (無) | `[{ schedule_id, prompt, fire_at }]` |
| `schedule_cancel` | `schedule_id: string` | `{ cancelled: boolean }` |

工具描述文字必須明確寫出:排程僅存在於目前 process/session,關閉或重啟 CLI 後會消失——避免模型對使用者做出「我會在你關掉終端機後提醒你」這類無法兌現的承諾。

### 5.2 元件(新 crate,暫名 `codex-rs/schedule`)

- `ScheduleStore`:`schedule_id → { thread_id, prompt, fire_at, cancel_token }`,由 `Session`/`CodexThread` 持有,結構比照 `unified_exec` 的 `ProcessStore`。
- `spawn_schedule_timer(session, thread_id, prompt, delay)`:`tokio::spawn` 一個 task,`tokio::select!` 在 `time_provider.sleep(delay)`(沿用 `sleep` 工具的可注入 `TimeProvider` 模式,測試時可用假時鐘)與 `cancel_token.cancelled()` 之間等待。觸發(非取消)時,送出 `Op::InterAgentCommunication{ trigger_turn: true, content: prompt }` 到原始 thread——與 ManageTask 共用同一條喚醒路徑。

### 5.3 限制與 TUI

- `delay_ms` 為 0 或負值在 handler 層直接拒絕。
- 建議設定合理的延遲上限(例如 24 小時)作為 config 預設值,防止誤用,架構上雖不強制(process 生命週期本身即是自然上限)。
- Thread 提前結束時,尚未觸發的 timer 需連同 `cancel_token` 一起清掉——這是全新的清理掛鉤,沒有既有機制可沿用,需在實作時新增(比照 `CleanBackgroundTerminals` 的角色,但作用在 `ScheduleStore` 上)。
- TUI:新增 `/schedules` 指令列出待觸發排程與倒數,並在 footer 顯示「N 個排程待觸發,最近一個在 Xm 後」,樣式比照 `UnifiedExecFooter`。

## 6. 共用資料流(喚醒路徑)

1. `manage_task_start` 或 `schedule_prompt` 被呼叫,以發起時的 `thread_id`/`Session` 註冊一筆背景項目(process 或 timer)。
2. 一個持有 `Arc<Session>` 與原始 thread 參照的 `tokio::spawn` watcher 在背景等待(process exit-watcher 或 timer)。
3. 完成/觸發時,watcher 組出結果內容(exit code + 截斷輸出,或排程的 prompt 原文),送出 `Op::InterAgentCommunication{ trigger_turn: true, content, ... }` 到該 session 的 submission queue。
4. `op_starts_turn()` 判斷 `trigger_turn: true`:thread 若 idle,直接以此內容作為新 turn 的起始 user 訊息;若正在跑其他 turn,依既有行為排入 mailbox,下一個 turn 開始時附帶出現。
5. 模型把 exit code / 排程 prompt 當作一般對話內容看到並繼續處理。

## 7. 錯誤處理

**ManageTask**

- Spawn 失敗(sandbox 拒絕、指令不存在)→ 工具呼叫當下同步回傳錯誤,不建立 `task_id`。
- Process 被外部殺掉(如 OOM)→ 走既有 `ExecCommandEnd` 路徑,exit code 呈現異常值,無需特殊處理。
- 對不存在的 `task_id` 呼叫 `manage_task_output`/`manage_task_stop` → 回傳型別化工具錯誤,不 panic。
- Thread/session 結束時的孤兒 process 清理沿用既有 `Op::CleanBackgroundTerminals`。

**Schedule**

- 對已觸發或不存在的 `schedule_id` 呼叫 `schedule_cancel` → 回傳型別化工具錯誤(是否改為 idempotent no-op,留待實作計畫階段決定)。
- Thread 提前結束 → 連同尚未觸發的 `cancel_token` 一併清除(新清理邏輯,見 5.3)。
- `delay_ms` 驗證失敗(0、負值、超過上限)→ handler 層直接拒絕,不建立 `schedule_id`。

## 8. 測試策略

- 兩個功能都在 `core/suite` 用 `test_codex` 撰寫整合測試(符合 AGENTS.md「agent 邏輯變更需要整合測試」規範):驗證背景任務/排程啟動後**當前 turn 不受阻塞**,並用假的 `TimeProvider`/mock process 讓任務完成,驗證**新 turn 被自動觸發**且注入內容符合預期。
- Schedule 測試一律透過可注入的 `TimeProvider` 控制時間,不做真實 sleep,確保 CI 執行時間可控。
- ManageTask 針對 facade 的 `task_id` 對應與喚醒裝飾器寫單元測試,重用既有 `unified_exec` 測試 fixture。
- TUI 針對 `/ps`、`/schedules` 的新渲染狀態(pending / running / notified)撰寫 snapshot 測試。

## 9. Feature Gating

- 新增 `Feature::ManageTask`、`Feature::Schedule`,各自獨立 config key,皆從 `Stage::UnderDevelopment` 起始,可分別開關、分別上線,互不影響。

## 10. 開放問題(留待實作計畫階段解決)

1. ManageTask 的完成通知該直接重用 `InterAgentCommunication`(語意上是為多 agent 通訊設計,`AgentPath` 欄位對單一背景任務略顯多餘),還是新增一個更輕量的專用 `Op` 變體(如 `Op::BackgroundTaskCompleted`)?兩者都能透過 `op_starts_turn` 的既有判斷邏輯喚醒 idle session,差異只在協定的語意乾淨度與未來維護成本。
2. `schedule_cancel`/`manage_task_stop` 對已完成/不存在 id 的呼叫,回傳型別化錯誤還是 idempotent 成功,需與現有工具錯誤慣例(參考其他 handler 的既有作法)對齊後決定。
3. Schedule 延遲上限的實際數值(建議 24 小時起)與是否可由 config 覆寫,待實作時與既有 config 慣例核對。

## 11. 範圍外(未來可能擴充,不在本次實作)

- 跨 process 持久化的排程(真正的 daemon/OS cron)。
- Schedule 的重複性(cron)排程。
- ManageTask 的互動式輸入(stdin)支援——目前僅涵蓋「丟命令、等結果」的批次語意。
