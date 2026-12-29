# Deepseek-harness-with-rust

官方 DeepSeek Harness 很好用，但它是網頁架構，一開介面就吃掉約 **1.98 GB** 記憶體。
這個專案是同一個想法的輕量版：用 Rust 寫的原生桌面程式，沒有 webview、沒有 Node、沒有瀏覽器引擎。

- UI：[egui](https://github.com/emilk/egui)（immediate-mode + OpenGL），中文靠 Windows 的 DirectWrite 系統字型 fallback，不內嵌字型檔
- HTTP：[ureq](https://github.com/algesten/ureq) blocking client，TLS 用 Windows 內建的 Schannel
- 目標：單一 exe，記憶體占用壓在幾十 MB 等級（實際數字等 Windows 上實測）

## 目前狀態：v0.1.0

先做最簡單的對話，Windows 優先：

- [x] 聊天視窗，串流回覆（SSE）
- [x] 思考過程摺疊顯示（API 有送 `reasoning_content` 時）
- [x] 模型選擇：`deepseek-flash` / `deepseek-v4-pro`，也可自填
- [x] API key / Base URL 設定，存在 `%APPDATA%\DeepseekHarnessRust\config.json`
- [x] 停止生成、新對話
- [ ] 工具呼叫（讀檔、跑指令）— 之後的版本
- [ ] Markdown 渲染、對話存檔 — 之後的版本

## 使用

1. 到 [DeepSeek 平台](https://platform.deepseek.com) 拿 API key
2. 開程式，點「設定」貼上 key，按「儲存設定」
3. 下面打字，Enter 送出，Shift+Enter 換行

不想把 key 存進檔案的話，設定環境變數 `DEEPSEEK_API_KEY` 也可以，程式會優先用它。
注意：設定檔裡的 key 是**明文**，把那個檔案當密碼看待。

Base URL 預設 `https://api.deepseek.com`（OpenAI 相容格式），
也可以改成其他相容的 endpoint。

## 自己編譯

需要 Rust stable：

```powershell
cargo build --release
# 產物：target\release\deepseek-harness-rust.exe
```

GitHub Actions 的 workflow 會在 push 到 main 時用 windows-latest 編譯，
把 exe 上傳成 artifact；推 `v*` tag 時另外發到 Releases。

## 為什麼不用 Tauri / Electron

因為問題就是網頁架構太胖。Tauri 雖然比 Electron 輕，骨子裡還是 webview；
egui 是直接畫原生視窗，這正是這個專案存在的理由。
