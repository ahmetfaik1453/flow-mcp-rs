# flow-mcp (Rust Edition)

High-performance, zero-Playwright, native Rust rewrite of the **Google Flow MCP Server** (`flow-mcp`).

Drives Google Flow (`https://flow.google.com`) and Google Flow Music (`https://www.flowmusic.app`) directly over a custom async RFC 6455 WebSocket Chrome DevTools Protocol (CDP) client, paired with a native Tokio HTTP/1.1 Studio web server and MCP JSON-RPC 2.0 stdio transport.

## Performance Architecture

- **Single Native Binary**: Compiled with `opt-level = 3`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and `strip = true` — zero Node.js/V8 cold start, zero Playwright driver overhead.
- **Direct RFC 6455 WebSocket CDP Engine (`src/cdp.rs`)**: Native async TCP + WebSocket framing with `TCP_NODELAY`, multiplexed request IDs, and direct Chrome CDP event dispatch.
- **Zero-Copy / Streaming HTTP Studio Server (`src/http.rs`)**:
  - `studio/index.html` embedded at compile time (`include_str!`).
  - Constant-time token authentication (`ct_eq`) + `Host` DNS-rebinding guard.
  - 64 KB chunked file streaming for `/media` with full `Range: bytes=start-end` (`206 Partial Content`) support.
  - Streaming `/api/upload` up to 200 MB directly to disk without buffering the entire payload in RAM.
- **Event-Driven Job Queue (`src/queue.rs`)**: Lock-free wakeups via `tokio::sync::Notify`, configurable concurrency (`FLOW_MCP_CONCURRENCY`), automatic scene chaining/referencing, and `patient()` timeout protection (`FLOW_MCP_PATIENCE_MS`).
- **Parallel Media Pipeline (`src/assemble.rs`, `src/captions.rs`)**: Parallel `ffprobe` inspection, native Rust dynamic-programming LCS alignment for caption timing, and local `whisper.cpp` + `ffmpeg` ASS/SRT rendering.

## Requirements

- Rust toolchain (`rustc` >= 1.63, `cargo` >= 1.65)
- Google Chrome or Chromium (for Flow CDP automation)
- `ffmpeg` and `ffprobe` (for `flow_assemble`, `flow_captions`, `flow_transcribe`, and scene chaining)
- Optional: `whisper-cli` / `whisper.cpp` (for local transcription and captions)
- Optional: `GEMINI_API_KEY` or `~/.flow-mcp/gemini-key` (for Gemini TTS narration voices)

## Build & Install

```bash
cargo build --release
# Binary is produced at: target/release/flow-mcp
```

Run tests:

```bash
cargo test
```

## Usage

### 1. First-Time Google Flow Login
Opens a dedicated Chrome profile on `https://flow.google.com` so you can sign in once:

```bash
./target/release/flow-mcp login
```

### 2. Run Standalone Studio Web UI
Launches the local Studio panel (default `http://127.0.0.1:8787`):

```bash
./target/release/flow-mcp studio
```

### 3. Configure in MCP Clients (Claude Desktop, Claude Code, Codex, Cursor)

Add to your MCP configuration (`claude_desktop_config.json` or `.mcp.json`):

```json
{
  "mcpServers": {
    "flow-mcp": {
      "command": "/absolute/path/to/flow-mcp"
    }
  }
}
```

## Supported MCP Tools (21 Total)

| Category | Tools |
| :--- | :--- |
| **Session & Queue** | `flow_status`, `flow_generate`, `flow_wait`, `flow_cancel`, `flow_retry` |
| **Project Media** | `flow_assets`, `flow_download`, `flow_agent_images`, `flow_edit`, `flow_continue`, `flow_trash` |
| **Characters** | `flow_character`, `flow_character_edit`, `flow_characters` |
| **Creative & Audio** | `flow_techniques`, `flow_voices`, `flow_narrate`, `flow_music` |
| **Post-Production** | `flow_assemble`, `flow_transcribe`, `flow_captions` |

Plus all 5 Studio HTTP API endpoints (`discard`, `set_key`, `outputs`, `caption_preview`, `caption_setup`), `/api/health`, `/api/upload`, `/media`, and automatic multi-process Owner/Client forwarding (`RemoteCore`).

## Environment Variables

| Variable | Default | Description |
| :--- | :--- | :--- |
| `FLOW_MCP_PORT` | `8787` | Localhost Studio & Owner HTTP port |
| `FLOW_MCP_CDP_PORT` | `9333` | Chrome DevTools Protocol debugging port |
| `FLOW_MCP_HOME` | `~/.flow-mcp` | Config, token, Chrome profile, and uploads directory |
| `FLOW_MCP_OUTPUT` | `~/flow-mcp-out` | Generated media output directory |
| `FLOW_MCP_CONCURRENCY` | `3` | Max concurrent generation workers (`1..=10`) |
| `FLOW_MCP_PATIENCE_MS` | `45000` | Timeout before slow calls return a `task-*` ID |
| `FLOW_MCP_CHROME` | auto-detect | Custom Chrome/Chromium binary path |
| `FLOW_MCP_FFMPEG` / `FLOW_MCP_FFPROBE` | `ffmpeg` / `ffprobe` | Custom FFmpeg binary paths |
| `GEMINI_API_KEY` | — | Optional Google AI Studio API key for Gemini TTS |
