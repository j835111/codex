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
- **`InterAgentCommunication` mailbox(`core/src/session/input_queue.rs`、`core/src/agent/control/execution.rs::op_starts_turn`)**:目前用於子 agent 完成時通知父 thread——`trigger_turn: true` 會在 thread idle 時直接開新 turn,`trigger_turn: false` 則靜靜排入 mailbox,等下一個 turn 開始時才附帶出現。**初稿曾打算直接重用這個機制,但經 `codex review` 審查後確認不適用**(見 2.1):它送出的內容會被序列化成 `ResponseItem::AgentMessage`(agent 對 agent 的通訊信封),不是真正的使用者訊息。
- **`CodexThread::try_start_turn_if_idle` / `inject_user_message_without_turn`(`core/src/codex_thread.rs:319`、`:455`)**:這才是 ManageTask/Schedule 真正該用的一對函式。`try_start_turn_if_idle(items)` 的文件明確寫著「the required entry point for extensions that want to launch model-visible work」——只有在 thread 真正 idle(無進行中 turn、無排隊 turn、非 Plan mode)時才會啟動新 turn,若被拒絕會把 `items` 原封不動退回供呼叫端決定如何處理。`inject_user_message_without_turn(message)` 建構真正的 `ResponseItem::Message{ role: "user", ... }` 並只登記進歷史、不啟動新 turn。兩者組合起來正好對應「idle 就開新 turn,忙碌就排入下一個 turn」的需求,且產生的是貨真價實的使用者訊息。
- **`sleep` 工具與 `TimeProvider`**:`core/src/tools/handlers/sleep.rs` 提供可注入的 `TimeProvider` trait 與 `tokio::select!` 對 `activity_rx` 監聽提早喚醒的模式,是計時器實作與測試的良好範例,但它會**阻塞目前 turn**,不適合直接拿來做 Schedule(Schedule 需要釋放目前 turn,獨立於 turn 之外之後觸發)。
- **`Feature` 註冊表(`codex-rs/features`)**:`Feature` enum + `FeatureSpec{ id, key, stage, default_enabled }`,新功能建議從 `Stage::UnderDevelopment` 開始。
- **AGENTS.md 規範**:盡量不要把新邏輯堆進 `core/`,優先放到新 crate 或既有非 core crate;所有注入到模型 context 的片段需在 `core/context` 實作 `ContextualUserFragment`;agent 邏輯變更需要 `core/suite` 整合測試;單次變更的 diff 建議控制在 ~800 行內(複雜邏輯 500 行內),過大應分階段。

結論:沒有找到跟 Schedule 完全對應的既有機制(需要新建);ManageTask 則有 `unified_exec` 這個 90% 現成的地基,加上下方 2.1 節的喚醒機制,可以用「薄封裝」的方式組出來。

### 2.1 `codex review` 發現的設計錯誤:不可用 `InterAgentCommunication` 送結果

規格初稿提交後,依使用者要求用 `codex review --commit <sha>` 對這份文件做了一次審查,抓到一個 P1 等級的實質設計錯誤:

> `Op::InterAgentCommunication` 會被持久化、回放成 `ResponseItem::AgentMessage`(`InterAgentCommunication::to_model_input_item()`),所以模型看到的會是一個 agent 通訊信封,而不是使用者訊息。這會改變每一個排程 prompt 的 turn 語意——例如一個提醒 prompt 會以 `/root -> /root` 的 agent 通訊格式出現,而不是使用者輸入——並可能繞過只認真實使用者/contextual-user 訊息的程式路徑(`core/src/context_manager/history.rs::is_user_turn_boundary` 明確只認 `role == "user"` 的 `Message`)。

跟進調查後確認 `CodexThread::try_start_turn_if_idle` + `inject_user_message_without_turn` 是更正確的既有機制(見上方條列),已據此修正第 4、5、6 節的設計。

## 3. 架構總覽

兩個功能都是新的 tool family,走現有的工具分派管線;兩者都透過 `CodexThread::try_start_turn_if_idle`(idle 時)/ `inject_user_message_without_turn`(忙碌時排入下一個 turn)把背景結果送回原始 thread,產生真正的 `role: "user"` 訊息;兩者都各自用獨立的 `Feature` key gate,起始於 `Stage::UnderDevelopment`,可各自獨立開關上線。

- **ManageTask**:薄封裝(facade)在既有 `UnifiedExecProcessManager` 之上(`tty=false`),只新增(a)乾淨、非 PTY 語意的工具 schema,(b)在既有 `spawn_exit_watcher` 上加一層喚醒裝飾器,呼叫 `try_start_turn_if_idle`/`inject_user_message_without_turn`。
- **Schedule**:全新的小型 crate,持有自己的 `ScheduleStore`,用 `tokio::spawn` + 可注入的 `TimeProvider` 實作一次性延遲計時器,觸發時走同一條喚醒路徑。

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
- **唯一新邏輯**:在既有 `spawn_exit_watcher` 上加一個喚醒裝飾器。進程結束時,除了照常送 `EventMsg::ExecCommandEnd`,額外組出結果文字「背景任務 <task_id>(`<command>`)已結束,exit code = <N>。<截斷過的輸出摘要>」,先呼叫發起該任務之 thread 的 `try_start_turn_if_idle([message])`;若因 thread 忙碌被拒絕,改呼叫 `inject_user_message_without_turn(message)` 排入下一個 turn。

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
- `spawn_schedule_timer(session, thread_id, prompt, delay)`:`tokio::spawn` 一個 task,`tokio::select!` 在 `time_provider.sleep(delay)`(沿用 `sleep` 工具的可注入 `TimeProvider` 模式,測試時可用假時鐘)與 `cancel_token.cancelled()` 之間等待。觸發(非取消)時,呼叫原始 thread 的 `try_start_turn_if_idle([prompt])`;若被拒絕則改用 `inject_user_message_without_turn(prompt)` 排入下一個 turn——與 ManageTask 共用同一條喚醒路徑。

### 5.3 限制與 TUI

- `delay_ms` 為 0 或負值在 handler 層直接拒絕。
- 建議設定合理的延遲上限(例如 24 小時)作為 config 預設值,防止誤用,架構上雖不強制(process 生命週期本身即是自然上限)。
- Thread 提前結束時,尚未觸發的 timer 需連同 `cancel_token` 一起清掉——這是全新的清理掛鉤,沒有既有機制可沿用,需在實作時新增(比照 `CleanBackgroundTerminals` 的角色,但作用在 `ScheduleStore` 上)。
- TUI:新增 `/schedules` 指令列出待觸發排程與倒數,並在 footer 顯示「N 個排程待觸發,最近一個在 Xm 後」,樣式比照 `UnifiedExecFooter`。

## 6. 共用資料流(喚醒路徑)

1. `manage_task_start` 或 `schedule_prompt` 被呼叫,以發起時的 `thread_id`/`Session` 註冊一筆背景項目(process 或 timer)。
2. 一個持有 `Arc<CodexThread>` 與原始 thread 參照的 `tokio::spawn` watcher 在背景等待(process exit-watcher 或 timer)。
3. 完成/觸發時,watcher 組出結果內容(exit code + 截斷輸出,或排程的 prompt 原文)並包成 `ResponseItem::Message{ role: "user", ... }`,呼叫 `thread.try_start_turn_if_idle([item])`。
4. 若 thread 當下 idle,`try_start_turn_if_idle` 直接以此內容啟動新 turn;若被拒絕(有進行中/排隊中的 turn,或 Plan mode),watcher 改呼叫 `thread.inject_user_message_without_turn(message)`,內容原封不動排入歷史,下一個 turn 開始時自然出現在 context 裡。
5. 模型把 exit code / 排程 prompt 當作一般的使用者訊息看到並繼續處理,不會出現 agent 通訊信封格式。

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

1. ~~ManageTask 的完成通知該用 `InterAgentCommunication` 還是專用 `Op`~~——已由 `codex review` 於 2.1 節解決:兩者都不用,改採 `try_start_turn_if_idle`/`inject_user_message_without_turn`。實作時仍需確認 `try_start_turn_if_idle` 對「有排隊中的使用者 turn」與「Plan mode」的拒絕行為是否都適合直接 fallback 到 `inject_user_message_without_turn`,或某些拒絕原因需要不同處理(例如 Plan mode 下或許該直接丟棄或改用其他提示方式)。
2. `schedule_cancel`/`manage_task_stop` 對已完成/不存在 id 的呼叫,回傳型別化錯誤還是 idempotent 成功,需與現有工具錯誤慣例(參考其他 handler 的既有作法)對齊後決定。
3. Schedule 延遲上限的實際數值(建議 24 小時起)與是否可由 config 覆寫,待實作時與既有 config 慣例核對。
4. `try_start_turn_if_idle`/`inject_user_message_without_turn` 目前是否已有 public/pub(crate) 的可見度供新 crate(`codex-rs/schedule`)與 `manage_task` handler 呼叫,或需要調整可見度/新增一層薄介面,待實作時確認。

## 11. 範圍外(未來可能擴充,不在本次實作)

- 跨 process 持久化的排程(真正的 daemon/OS cron)。
- Schedule 的重複性(cron)排程。
- ManageTask 的互動式輸入(stdin)支援——目前僅涵蓋「丟命令、等結果」的批次語意。
- **TUI 呈現(`/schedules` 指令、footer 倒數提示、ManageTask 於 `/ps` 中的 `[task]` 標籤)**——實作計畫階段(見 `docs/superpowers/plans/2026-07-10-manage-task.md`、`2026-07-10-schedule.md`)撰寫時發現,這部分需要額外的協定層級調查(例如 Schedule 目前完全沒有對應的 `EventMsg`/app-server RPC 可以讓 TUI 得知排程狀態,需要新增協定事件與 RPC,而非單純加一個 slash command;ManageTask 是否能在既有 `ExecCommandBegin` 事件中區分「由 manage_task_start 觸發」也未確認),精確度不足以在未經驗證的情況下寫出可靠的實作步驟,因此延後為後續計畫,不在本次兩份計畫中實作。ManageTask/Schedule 的核心工具功能(啟動、查詢、停止、主動喚醒)不受影響,只是使用者在 TUI 中暫時看不到專屬的排程/任務列表(ManageTask 的背景 process 仍會出現在既有 `/ps` 輸出中,只是沒有專屬標籤)。
