# 🛰️ Kiro Spaces

**Kiro Spaces** là một ứng dụng/tính năng viết bằng **Rust**, hoạt động như *Hugging Face Spaces cho AI Agent* và tích hợp trực tiếp vào **Kiro** qua MCP.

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

Planner Sentie nhận catalog agent (capabilities, kind, MCP) và phải trả về JSON khớp schema; plan được kiểm tra (agent không tồn tại → định tuyến lại, id trùng, phụ thuộc vòng). Bước độc lập chạy song song (`max_parallel`), bước phụ thuộc nhận output của bước trước làm context, bước có phụ thuộc lỗi bị *skipped*. Lịch sử ghi vào `.kspaces/tasks.jsonl`.

![Orchestrate](docs/ui-orchestrate.png)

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

## Kiểm thử

```bash
cargo test
```

46 test (41 unit + 5 integration): mock llama-server cho Sentie, mock Microsoft Graph Copilot, `kiro-cli` giả lập, chạy binary `kspaces mcp` thật qua stdio, MCP qua HTTP, webhook Teams có chữ ký, proxy Space app.

## Giấy phép

MIT. Thư mục `assets/ecc/` chứa một phần ECC (© Affaan Mustafa, MIT — xem `assets/ecc/LICENSE`, commit gốc trong `assets/ecc/UPSTREAM_COMMIT`).
