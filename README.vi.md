# OrchestraAI

Tên lệnh `kspaces`, đường dẫn GitHub và khóa MCP `kiro-spaces` được giữ nguyên. Một số ảnh minh họa được chụp trước khi đổi tên.

[English guide](README.md) · [Kiến trúc](docs/architecture.md) · [Benchmark](benchmarks/README.md)

## Dùng thử trên máy cá nhân

Cần Rust stable, Cargo và Python 3.10 trở lên. Chạy từ thư mục gốc của dự án.

```sh
cargo build --locked
./target/debug/kspaces -c demo/local.toml serve
```

Mở http://127.0.0.1:7860/demo rồi chọn **Run locally**. Thử đổi tổng dự kiến từ 899 thành 900 để xem cách hai agent đối soát chênh lệch. Bản demo dùng phép tính xác định, không gọi API mô hình. Dùng số liệu giả vì ứng dụng lưu lịch sử vào máy.

Phần dưới hướng dẫn cấu hình đầy đủ. Hãy đọc [hướng dẫn bảo mật](SECURITY.md) trước khi bật kết nối bên ngoài.


**OrchestraAI** là một ứng dụng/tính năng viết bằng **Rust**, hoạt động như *Hugging Face Spaces cho AI Agent* và tích hợp trực tiếp vào **Kiro** qua MCP.

| Yêu cầu | Cách đáp ứng |
|---|---|
| Quản lý tất cả Agent từ một giao diện chung, gồm **Kiro** và **Copilot trong Microsoft Teams** | Web console `kspaces serve` (gallery Spaces, bảng Agents, health check, hỏi trực tiếp) + CLI + MCP. Agent `kiro` (Kiro CLI) và `copilot-teams` (Microsoft Graph Copilot Chat API + Teams webhook) có sẵn. |
| Tích hợp model **Sentie1.0-3B.F16.gguf** để điều phối, chia việc cho các LLM/agent có MCP | `orchestrator` chạy GGUF bằng llama.cpp `llama-server` (tự khởi động), sinh plan JSON **bị ràng buộc bằng JSON-schema** (trường `agent` là enum các agent đã đăng ký), thực thi DAG song song, rồi tổng hợp kết quả. Có planner heuristic dự phòng khi model chưa sẵn sàng. |
| Tích hợp bộ harness như **[ECC](https://github.com/affaan-m/ECC)** cho review code, phát triển AI Agent, debug | Nạp toàn bộ `agents/`, `commands/`, `skills/` của ECC (bundle sẵn một phần, `kspaces ecc sync` để lấy đủ 72 agents · 99 commands · 328 skills). Review (checklist tĩnh + ECC `code-reviewer`), Debug (parse lỗi build + ECC `build-error-resolver`), Eval agent (kiểu ECC `agent-eval`), scaffold Space mới, xuất ECC sang `.kiro/`. |

![Spaces](docs/ui-spaces.png)

## Kiến trúc

```
                ┌──────────── Kiro IDE / Kiro CLI ────────────┐
                │  .kiro/settings/mcp.json → kspaces mcp      │
                └───────────────┬─────────────────────────────┘
 Teams channel ── outgoing webhook (HMAC) ──┐   │ MCP (stdio | HTTP /mcp)
 Teams channel ◀─ Adaptive Card (incoming) ─┤   ▼
                                     ┌──────────────────────────┐   Web console :7860
                                     │           Hub            │◀─ REST /api/*
                                     │ registry · spaces · tasks│
                                     └──┬───────────┬───────────┘
              Sentie1.0-3B.F16.gguf ◀───┤ plan/route│ execute DAG (song song)
              (llama-server, JSON schema)           ▼
   ┌────────┬──────────────┬──────────┬────────────┬────────────┬──────────────┐
   │ kiro   │ copilot-teams│ mcp-stdio│ mcp-http   │ openai-compat│ ecc-* persona│ process / Space
   │kiro-cli│ Graph Copilot│  server  │  server    │ Ollama/vLLM… │ (ECC prompt) │
   └────────┴──────────────┴──────────┴────────────┴────────────┴──────────────┘
```

| Module | Nội dung |
|---|---|
| `src/agents/` | Trait `Agent` + 7 connector: `kiro-cli`, `copilot-teams`, `mcp-stdio`, `mcp-http`, `openai`, `process`, `persona` (ECC) |
| `src/spaces/` | Space = thư mục `spaces/<id>/` có `space.toml` + `README.md`; start/stop app, log, readiness, reverse proxy `/spaces/<id>/app/` |
| `src/orchestrator/` | `sentie.rs` (quản lý llama-server + GGUF), `planner.rs` (plan có schema, kiểm tra/sửa plan, heuristic), `mod.rs` (thực thi DAG, tổng hợp) |
| `src/mcp/` | MCP client (stdio + Streamable HTTP/SSE) và server (tools, prompts = ECC commands, resources = ECC agents) |
| `src/harness/` | `ecc.rs` (catalog ECC), `review.rs`, `debug.rs`, `eval.rs`, `scaffold.rs`, `kiro_export.rs` |
| `src/integrations/teams.rs` | Xác thực HMAC outgoing webhook, Adaptive Card |
| `src/web/` | REST API, `/mcp`, `/integrations/teams/outgoing`, giao diện một file |

## Bắt đầu nhanh

```bash
cargo build --release
```

```bash
./target/release/kspaces init          # tạo kspaces.toml, spaces/, models/
```

Đặt model vào `models/Sentie1.0-3B.F16.gguf` và cài llama.cpp (`llama-server` trong PATH), hoặc trỏ `orchestrator.endpoint` tới một server OpenAI-compatible đang chạy GGUF đó.

```bash
./target/release/kspaces serve         # http://127.0.0.1:7860
```

### Cài trên Windows

Cần Git, Rust (MSVC) và Visual Studio Build Tools (C++) để biên dịch. Chạy trong PowerShell:

```powershell
winget install Git.Git Rustlang.Rustup
winget install Microsoft.VisualStudio.2022.BuildTools --override "--wait --quiet --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

Mở PowerShell mới rồi build và cài `kspaces.exe` vào `%USERPROFILE%\.cargo\bin` (rustup đã thêm thư mục này vào PATH):

```powershell
git clone https://github.com/Harryndt-github/kiro-spaces.git; cd kiro-spaces
cargo install --path .
kspaces init
kspaces serve
```

Cài các CLI rồi đăng nhập từ tab **Connections** (mỗi máy đăng nhập một lần; phiên
đăng nhập không chép được từ máy khác):

```powershell
irm https://claude.ai/install.ps1 | iex      # Claude Code (bản native claude.exe)
npm install -g @openai/codex                 # Codex (cần Node.js)
```

Trên Windows, `claude`/`codex` cài qua npm là file `.cmd`; OrchestraAI tự tìm theo
`PATHEXT`. File `.cmd` không nhận xuống dòng trong tham số, nên prompt truyền qua
tham số (`{system}`, `{prompt}`) được nối thành một dòng: nên dùng bản `claude.exe`
native ở trên. Nút "Open in Terminal" mở một cửa sổ Command Prompt.

### Tích hợp vào Kiro

```bash
kspaces kiro export --target /path/to/your/project
```

Lệnh ghi vào workspace Kiro:

- `.kiro/settings/mcp.json` — server `kiro-spaces` (stdio; `--remote http://127.0.0.1:7860/mcp` để dùng HTTP). Các server khác được giữ nguyên.
- `.kiro/steering/kiro-spaces.md` (always) + `ecc-<agent>.md` (manual, gọi bằng `#ecc-code-reviewer`).
- `.kiro/agents/ecc-*.json` — custom agent cho Kiro CLI (`kiro-cli chat --agent ecc-code-reviewer`).
- `.kiro/hooks/ecc-review-on-save.kiro.hook`, `ecc-debug-build.kiro.hook`.

MCP tools Kiro nhìn thấy: `agents_list`, `agent_invoke`, `plan_task`, `orchestrate`, `orchestrator_status`, `spaces_list`, `space_control`, `ecc_catalog`, `ecc_get`, `harness_review`, `harness_debug`, `harness_eval`, `teams_notify`. ECC commands được expose thành MCP prompts (`ecc-code-review`, `ecc-plan`, …), ECC agents thành resources `ecc://agent/<name>`.

### Microsoft Teams / Copilot

| Chiều | Cấu hình |
|---|---|
| Hub → Copilot | `MS_GRAPH_TOKEN` = delegated Graph token của user có license Microsoft 365 Copilot, hoặc `tenant_id` + `client_id` + `refresh_token_env` để tự refresh. Gọi `POST /copilot/conversations` rồi `/chat`. |
| Teams → Hub | Tạo *Outgoing webhook* trong Teams trỏ tới `https://<host-public>/integrations/teams/outgoing`, đặt security token vào `TEAMS_OUTGOING_SECRET`. @mention kèm task → hub trả lời ngay (giới hạn 5 s của Teams) rồi điều phối nền. Lệnh: `help`, `agents`, `status <task-id>`. |
| Hub → Teams | `TEAMS_INCOMING_WEBHOOK_URL` (Workflows/incoming webhook) — kết quả gửi dạng Adaptive Card. |

### Harness ECC

```bash
kspaces ecc sync                                  # clone ECC vào vendor/ECC, rồi đặt harness.ecc_path
kspaces ecc list skill -q eval
kspaces review                                    # review thay đổi chưa commit; exit 2 nếu Block (dùng cho CI/pre-commit)
kspaces review --base origin/main --backend kiro  # chạy pass LLM bằng Kiro
kspaces debug cargo test                          # parse lỗi rustc/tsc/gcc/go/python + kế hoạch sửa tối thiểu
kspaces new my-agent --template persona --persona security-reviewer
kspaces eval spaces/release-notes/eval.toml --agents release-notes
```

Verdict theo đúng tiêu chí ECC: **Approve** (không CRITICAL/HIGH) · **Warning** (chỉ HIGH) · **Block** (có CRITICAL). Snippet chứa secret được che trong báo cáo.

![Harness](docs/ui-harness.png)

### Claude, OpenAI, Gemini

Mỗi hãng có hai cách kết nối, trộn được trong cùng một task:

| Agent | Cách | Đăng nhập / khóa |
|---|---|---|
| `claude-cli` | Claude Code CLI | `claude auth login` (gói Claude.ai Pro/Max) |
| `codex-cli` | OpenAI Codex CLI | `codex login` (tài khoản ChatGPT) |
| `claude` | Anthropic API | `ANTHROPIC_API_KEY` (console.anthropic.com) |
| `openai` | OpenAI API | `OPENAI_API_KEY` (platform.openai.com) |
| `gemini` | Gemini API | `GEMINI_API_KEY` (aistudio.google.com → *Get API key*) |

- Agent CLI dùng lại gói đang đăng nhập bằng tài khoản Google/Gmail, không cần
  API key. Chỉ chạy được trên máy cá nhân, bị giới hạn lượt của gói cá nhân;
  nên chuyển sang agent API khi đưa vào vận hành doanh nghiệp.
- Gemini dùng API key: từ 18/6/2026 Google ngừng phục vụ tài khoản Google cá
  nhân trong Gemini CLI (lỗi "This client is no longer supported for Gemini
  Code Assist for individuals"), nên agent `gemini-cli` để tắt.
  Xem model dùng được với key của bạn: `kspaces models gemini`.
- Cấu hình mẫu: Gemini qua API key, Claude và OpenAI qua CLI.
  `claude`/`openai` (API) để `enabled = false` cho tới khi có khóa.
- Kiểm tra agent nào sẵn sàng (CLI đã đăng nhập, khóa hợp lệ):

```bash
kspaces agents --health
```

- `orchestrator.fallback_planner = "claude, claude-cli, codex-cli, gemini"`:
  khi Sentie (GGUF) không chạy, agent đầu tiên dùng được trong danh sách sẽ lập
  kế hoạch và tổng hợp kết quả.
- Agent `process` nhận `health_command`/`health_expect` để kiểm tra đăng nhập,
  và `{system}` trong `args` để truyền system prompt (nếu không có, system prompt
  được ghép vào đầu prompt).
- Claude API bật sẵn *server-side fallbacks*; Claude có `effort`
  (`low`…`max`, mặc định `high`), OpenAI/Gemini có `temperature` (chỉ gửi khi đặt).

```bash
kspaces run --agents claude-cli,codex-cli,gemini \
  "Viết hàm slugify bằng Rust, tìm hiểu quy tắc slug Unicode, rồi review code"
```

### NotebookLM

NotebookLM không có API cho tài khoản cá nhân (bản Enterprise cần giấy phép
Gemini Enterprise). Agent `notebooklm` dùng MCP server không chính thức
[notebooklm-mcp-cli](https://github.com/jacob-bd/notebooklm-mcp-cli): nó gọi API
nội bộ của Google bằng cookie trình duyệt, có thể hỏng khi Google thay đổi và
có thể không phù hợp điều khoản của Google — chỉ nên dùng cá nhân.

```bash
uv tool install notebooklm-mcp-cli
```
```bash
nlm login
```

Đặt `tool_args = { notebook_id = "…" }`, kiểm tra tên tham số bằng
`kspaces tools notebooklm`, rồi bật `enabled = true`.

### Theo dõi token và hạn mức

Mọi lời gọi agent được ghi vào `.kspaces/usage.jsonl`: số lượt, token vào/ra/cache,
model, chi phí (nếu biết). Xem bằng tab **Usage** hoặc:

```bash
kspaces usage --quota
```

- Agent API (Claude, OpenAI): token từ phản hồi và hạn mức thật từ header
  rate-limit của nhà cung cấp.
- `claude-cli`, `codex-cli`: token từ đầu ra JSON của CLI; USD của `claude-cli`
  là giá API tương đương, không phải tiền bị trừ.
- Gói thuê bao không công bố hạn mức còn lại cho ứng dụng khác, nên bạn đặt
  `budget` cho từng agent (`calls_5h`, `calls_24h`, `tokens_5h`, `tokens_24h`,
  `tokens_30d`, `usd_30d`). Khi hết budget, bộ điều phối tự bỏ qua agent đó.
- `quota_command` chạy lệnh báo hạn mức của chính nhà cung cấp, ví dụ
  `nlm usage` cho NotebookLM.

### Điều phối

```bash
kspaces plan "Write a spec for SSO login, then implement it, then review it for security issues and announce it in Teams"
kspaces run  "..." --notify-teams
```

Planner (Sentie, hoặc chuỗi `fallback_planner`) nhận catalog agent và trả về JSON khớp schema; plan được kiểm tra (agent không tồn tại → định tuyến lại, id trùng, phụ thuộc vòng). Bước độc lập chạy song song (`max_parallel`), bước phụ thuộc nhận output của bước trước làm context. Lịch sử ghi vào `.kspaces/tasks.jsonl`.

#### Bạn điều khiển task khi đang chạy

Tab **Orchestrate** có ba chế độ chạy:

| Chế độ | Hành vi |
|---|---|
| **Review the plan first** (`approve_plan`, mặc định trên web) | Lập kế hoạch rồi dừng: bạn sửa từng bước (agent, người review, nội dung, thứ tự), thêm/xoá bước, rồi bấm **Approve & run**. |
| **Approve every step** (`step`) | Mỗi bước dừng ở trạng thái *needs your OK* trước khi chạy. |
| **Run automatically** (`auto`) | Chạy thẳng (CLI, MCP, Teams dùng chế độ này). |

Trong lúc chạy hoặc sau khi xong, bạn có thể:

- **Pause / Resume / Cancel** task (Cancel dừng cả bước đang chạy).
- **Edit** một bước chưa chạy hoặc đã xong; bước bị sửa và các bước phụ thuộc chạy lại.
- **Run again** với góp ý ("What should change?"): agent nhận câu trả lời cũ cùng góp ý, các bước phụ thuộc chạy lại.
- **Skip** một bước: các bước sau vẫn chạy (bỏ qua có chủ ý không làm task thất bại).
- **Add a step** (follow-up) cho task đã xong: task mở lại, chạy bước mới rồi tổng hợp lại.
- Gửi **ghi chú** cho tất cả agent hoặc một bước: các bước chạy sau đó nhận ghi chú trong prompt.

#### Agent làm việc với nhau

Mỗi bước có thể có `review_by`: một agent khác đọc kết quả, trả lời `APPROVED` hoặc
`CHANGES REQUESTED` kèm góp ý; agent tác giả sửa lại cho tới khi được duyệt (tối đa
`max_rounds`, mặc định 2). Planner LLM được hướng dẫn tự gán reviewer cho bước code,
spec và tài liệu quan trọng; bạn cũng chọn reviewer trong trình sửa bước. Mọi trao đổi
(plan, output, review, bản sửa, ghi chú của bạn, kết quả) nằm trong khung
**Conversation** của task.

API: `POST /api/tasks {"task", "mode"}` rồi `POST /api/tasks/{id}/control` với một
trong các `action`: `approve_plan`, `pause`, `resume`, `cancel`, `set_mode`,
`set_plan`, `edit_step`, `add_step`, `approve_step`, `retry_step`, `skip_step`,
`message`. Ví dụ:

```bash
curl -X POST localhost:7860/api/tasks/$ID/control -H 'content-type: application/json' \
  -d '{"action":"retry_step","step":"s2","feedback":"Thêm phần xử lý lỗi"}'
```

![Orchestrate](docs/ui-orchestrate.png)

### Autopilot: agent tự thao tác trình duyệt (thay cho API)

Giống Skydive của OpenAI nhưng chạy trong OrchestraAI: một agent đọc trang web, bấm
và gõ như người dùng, để tự động hoá công việc trên các ứng dụng web **không có API**
(hoặc bạn không có quyền dùng API). "Bộ não" quyết định từng thao tác là **bất kỳ agent
nào** đã đăng ký: `copilot-teams` (Copilot trong Teams), `kiro`, `claude-cli`,
`codex-cli`, `agy-cli`… Mỗi bước, trang được chuyển thành văn bản (URL, tiêu đề, danh
sách nút/ô nhập đánh số, nội dung) cộng một ảnh chụp màn hình; agent trả về một thao
tác JSON (`click`, `type`, `goto`, `select`, `press`, `scroll`, `extract`, `ask_user`,
`done`), OrchestraAI thực hiện nó trong Chrome/Edge thật qua DevTools protocol.

- **Bạn vẫn điều khiển:** Pause (rồi tự thao tác trong cửa sổ trình duyệt), Resume,
  Stop, gửi chỉ dẫn mới giữa chừng, trả lời câu hỏi của agent.
- **Duyệt thao tác rủi ro:** gõ mật khẩu hoặc số thẻ, bấm Thanh toán / Đặt hàng / Xóa /
  Gửi / Đăng nhập… luôn chờ bạn bấm **Allow** (tắt bằng `approve_sensitive = false`).
  Gửi form đăng nhập (kể cả bằng Enter) hay form thanh toán cũng phải duyệt; hộp thoại
  `confirm()` của trang chỉ được chấp nhận khi bạn đã duyệt thao tác đó. Run chờ bạn quá
  `wait_timeout_secs` (mặc định 30 phút) sẽ tự dừng.
- **Giới hạn tên miền:** `allowed_domains` chặn agent rời khỏi các trang trong danh sách
  (kiểm tra sau mọi thao tác; lỡ ra ngoài thì tự quay lại).
- **Đăng nhập một lần:** trình duyệt của Autopilot dùng profile riêng
  (`.kspaces/autopilot/profile`), nên trang nào bạn đã đăng nhập trong cửa sổ đó thì lần
  sau không phải đăng nhập lại. Hoặc dùng chính Chrome của bạn: mở Chrome với
  `--remote-debugging-port=9222` rồi đặt `connect_url = "http://127.0.0.1:9222"`.
- **Recipe = API tự làm:** lưu một tác vụ có tham số rồi gọi như API, nhận JSON:

```toml
[autopilot]
brain = "copilot-teams"          # hoặc "kiro", "claude-cli", ...
allowed_domains = ["crm.example.com"]

[[autopilot.recipes]]
name = "lead_lookup"
task = "Mở CRM, tìm khách hàng {company} và lấy email, số điện thoại, trạng thái"
params = ["company"]
start_url = "https://crm.example.com/"
output = { email = "string", phone = "string", status = "string" }
```

```bash
curl -X POST localhost:7860/api/autopilot/recipes/lead_lookup/run \
  -H 'content-type: application/json' -d '{"params": {"company": "Acme"}}'
# → {"status":"done","answer":"…","data":{"email":"…","phone":"…","status":"…"}}
```

Chạy ở đâu cũng được:

| Nơi | Cách dùng |
|---|---|
| Web | tab **Autopilot**: xem ảnh trực tiếp, nhật ký từng bước, duyệt / trả lời / dừng; "Save as recipe" |
| Terminal | `kspaces autopilot "task" --url https://… --show` (hỏi duyệt ngay trong terminal; `--recipe lead_lookup --param company=Acme`) |
| Kiro / MCP | tool `autopilot_run`, `autopilot_recipe`, `autopilot_recipes` |
| Teams | `autopilot <task>`, `recipe lead_lookup company=Acme`; yêu cầu duyệt và kết quả được gửi lại kênh, trả lời `approve <id>`, `deny <id> <lý do>`, `answer <id> <text>` |

![Autopilot](docs/ui-autopilot.png)

### Trợ lý: chat hoặc nói để giao việc

Tab **Assistant** (mở mặc định) là một ô chat có linh vật: bấm ✎ để gõ hoặc bấm 🎙 để nói
(Chrome/Edge; chọn Tiếng Việt hoặc English; tick "Đọc câu trả lời" để nghe trả lời). Mỗi
yêu cầu được agent định tuyến (`autopilot.brain`, ví dụ Copilot hoặc Kiro) chuyển sang:

- **trả lời ngay** (câu hỏi đơn giản);
- **Autopilot**: tự mở ứng dụng web và làm (tìm, điền form, đọc dữ liệu…). Ảnh trình duyệt,
  nút **Cho phép / Không** khi cần duyệt; nếu agent hỏi, bạn trả lời luôn trong ô chat;
- **Điều phối**: viết, tóm tắt, code, phân tích… do các agent làm và gửi kết quả về chat.

API: `POST /api/assistant {"message": "...", "history": [...]}`.

Giọng nói dùng tính năng nhận giọng nói có sẵn của trình duyệt: Chrome gửi âm thanh lên
máy chủ của Google, Edge lên Microsoft. Không muốn vậy thì chỉ dùng chat.

![Assistant](docs/ui-assistant.png)

### Kiro Enterprise và Copilot qua Teams (không cần API)

**Kiro Enterprise (IAM Identity Center):** trong **Connections → Kiro**, nhập *Start URL*
(`https://d-xxxxxxxxxx.awsapps.com/start`) và *Region* mà admin cung cấp, bấm **Save**
rồi **Sign in**. OrchestraAI chạy
`kiro-cli login --license pro --identity-provider <URL> --region <region> --use-device-flow`
và hiện link kèm mã ngay trên trang: mở link, đăng nhập bằng tài khoản công ty, xác nhận.
Trạng thái lấy từ `kiro-cli whoami`. Hoặc cấu hình sẵn:

```toml
[[agents]]
id = "kiro"
kind = "kiro-cli"
kiro_start_url = "https://d-xxxxxxxxxx.awsapps.com/start"
kiro_region = "us-east-1"
```

**Copilot qua Teams (chế độ browser):** không cần đăng ký app Azure hay Graph token.
OrchestraAI mở Microsoft 365 Copilot Chat (`https://m365.cloud.microsoft/chat`, chính là
Copilot trong Teams) trong một trình duyệt ẩn, gõ yêu cầu và đọc câu trả lời, dùng
license Copilot của bạn. **Connections → Copilot → Sign in to Microsoft 365**: một cửa sổ
trình duyệt mở ra, bạn đăng nhập (kể cả MFA) một lần, cửa sổ tự đóng khi Copilot sẵn
sàng. Từ đó Copilot chạy ngầm. Khi không có Graph token thì chế độ này tự bật, hoặc chọn rõ:

```toml
[[agents]]
id = "copilot-teams"
kind = "copilot-teams"
mode = "browser"        # "teams": Copilot trong Teams; "graph": Microsoft Graph API
# url = "https://m365.cloud.microsoft/chat"
# headless = false      # muốn xem cửa sổ khi Copilot làm việc
# response_selector = "..."  # nếu Microsoft đổi giao diện và câu trả lời bị lấy sai
```

**Trang Copilot Chat bị công ty tắt nhưng trong Teams vẫn có Copilot:** chọn *Copilot app in
Teams* trong Connections (hoặc `mode = "teams"`). OrchestraAI mở Teams trên web, vào app
Copilot, tạo cuộc trò chuyện mới rồi mới gửi yêu cầu. Nó chỉ gõ vào ô nhập của Copilot, không
chạm vào chat với người khác. Nếu công ty cũng tắt Copilot ở đó, thẻ Copilot sẽ báo rõ.

Lưu ý: chế độ này phụ thuộc giao diện trang Copilot. Nếu Microsoft thay đổi giao diện, đặt
`response_selector`. Hãy dùng đúng tài khoản và theo chính sách của công ty bạn.

### Kết nối (đăng nhập trong app)

Tab **Connections** liệt kê mọi nhà cung cấp, trạng thái kết nối và cách đăng nhập:

- **Subscription sign-in** (Claude Code, Codex, Antigravity, NotebookLM, Kiro): nút
  **Sign in** chạy lệnh đăng nhập của CLI (`claude auth login`, `codex login`,
  `nlm login`, …) ngay từ app, hiện link trang đăng nhập và ô dán mã nếu CLI hỏi.
  CLI chỉ đăng nhập trong màn hình tương tác (Antigravity `agy`) được mở trong
  Terminal. Mỗi CLI tự lưu phiên đăng nhập trên máy (keychain / thư mục home), nên
  **chỉ cần đăng nhập một lần**, không phải mở CLI mỗi lần chạy app. Lệnh khác thì đặt
  `login_command = ["..."]` cho agent.
- **API key** (Claude API, OpenAI, Gemini): dán key vào ô và **Save**. Key lưu ở
  `.kspaces/secrets.toml` (quyền 0600 trên macOS/Linux), được dùng trước biến môi trường và không bao giờ
  được trả về trình duyệt.
- Công tắc **on** bật/tắt agent mà không cần sửa `kspaces.toml`
  (lưu ở `.kspaces/agent_overrides.json`).

![Connections](docs/ui-connections.png)

> **Về "SaaS chuẩn":** OrchestraAI chạy trên máy của bạn và dùng *gói thuê bao cá nhân*
> qua CLI chính chủ. Một dịch vụ SaaS nhiều người dùng chạy trên server không thể dùng
> gói thuê bao cá nhân (điều khoản của Anthropic, OpenAI, Google không cho phép chia sẻ
> hay host chúng); bản SaaS phải dùng API key (của từng người dùng hoặc của tổ chức).

## Space

```toml
# spaces/rust-reviewer/space.toml
[space]
title = "ECC Rust Reviewer"
emoji = "🦀"
sdk = "ecc"
tags = ["ecc", "review", "rust"]

[agent]                 # tùy chọn: đăng ký làm agent
kind = "persona"
persona = "rust-reviewer"
backend = "sentie"
capabilities = ["review", "rust"]

# [app]                 # tùy chọn: tiến trình dài hạn (Gradio, Streamlit, FastAPI…)
# command = "python3"
# args = ["app.py"]
# port = 7871           # truyền vào app qua biến PORT, proxy tại /spaces/<id>/app/
```

## Bảo mật

- Mặc định bind `127.0.0.1`. Khi mở ra ngoài, đặt `server.api_token_env` để yêu cầu `Authorization: Bearer` cho `/api` và `/mcp`.
- `harness.allow_shell = false` tắt các tool chạy lệnh (`harness_debug`, git).
- Webhook Teams được xác thực HMAC-SHA256 (so sánh constant-time).
- Các endpoint của Connections (chạy lệnh đăng nhập, lưu key, bật/tắt agent) bị từ chối
  khi server nghe ngoài `127.0.0.1` mà chưa đặt `server.api_token_env`.

## Kiểm thử

```bash
cargo test
```

Các bài kiểm thử bao gồm mock llama-server cho Sentie, mock Microsoft Graph Copilot, `kiro-cli` giả lập, chạy binary `kspaces mcp` thật qua stdio, MCP qua HTTP, webhook Teams có chữ ký, proxy Space app, vòng tác giả ↔ reviewer, duyệt kế hoạch / từng bước / chạy lại với góp ý / huỷ qua REST, và lưu API key không lộ ra API.

## Giấy phép

Xem [MIT License](LICENSE). Thư mục `assets/ecc/` chứa một phần ECC (© Affaan Mustafa, MIT — xem `assets/ecc/LICENSE`, commit gốc trong `assets/ecc/UPSTREAM_COMMIT`).
