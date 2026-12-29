# Deepseek-harness-with-rust

官方 DeepSeek Harness 很好用，但桌面版是 Electron + 網頁介面，一開就吃掉約 **1.98 GB** 記憶體。
這個專案是同一個後端的輕量前端：Rust + egui 原生視窗，沒有 webview、沒有瀏覽器引擎，
透過官方的 **ACP（Agent Client Protocol）** 連接本機真正的 Harness 後端（`dsh --profile acp`）。

所有動作都是真的後端請求，沒有任何模擬：

- 開啟時向後端 `initialize` → `session/list` → `session/new`，模型清單來自後端回傳的
  `configOptions`（後端已啟用的 provider / 模型）
- 切換模型送 `session/set_config_option`，介面等後端確認才更新
- 對話走 `session/prompt`，工具呼叫、思考過程、context 用量都來自後端的 `session/update`
- 工具許可走後端的 `session/request_permission`，在介面裡按允許/拒絕

## v0.6.0 功能

- Codex 風介面：最左側漢堡選單開關側邊欄，切換對話 / 設定
- 對話框左側 `＋` 加入檔案（圖片以 ACP image content 送出，其他檔案給後端 `resource_link`）
- 送出鍵旁邊切換模型與思考強度（清單與切換都走後端）
- 字體預設微軟正黑體（記憶體映射載入，不整檔讀進 RAM），回退系統字型
- 分批載入：先畫殼，再依序載設定 → 偵測/啟動後端 → 對話與模型清單
- 全非同步：後端 IO、檔案選擇、附件編碼都在背景執行緒，UI 不凍結
- 渲染精簡：OpenGL、無 MSAA、無 depth/stencil buffer、歷史訊息只渲染最近 200 則
- 多檔案安裝程式（Inno Setup）：安裝時自動偵測官方 Harness 位置並連結後端，
  找不到就引導安裝，不假裝連上
- 插件市場（漢堡選單）：來源切換「已安裝 / dsh-market」；已安裝清單讀後端
  profile 的 package.json，市場目錄抓 dsh-market 的官方格式索引，照官方
  semver 邏輯（includePrerelease）過濾掉與目前 dsh 版本不符的插件；
  點插件進它的詳情頁，安裝/移除都叫 harness CLI 真執行（先確認來源）
- 後端連上後自動檢查並用 harness 安裝 dsh-market（`dsh plugin --profile acp add dshmarket`）
- 檔案瀏覽（漢堡選單）：VSCode 風樹狀目錄 + 編輯器，外部/agent 改檔即時同步，
  編輯衝突跳提示不默默覆蓋
- 終端機（漢堡選單）：真 shell 管線，預設 PowerShell、回退 cmd
  （非 ConPTY，全螢幕互動程式不支援）
- 沒有任何內建 agent 功能：對話、模型、工具、插件全走 DeepSeek Harness 後端，
  這個專案只改介面
- 統一 `rust` profile（base+web+acp 同一後端行程）：插件、設定、模型同一個世界
- 插件界面（漢堡選單，設定上方）：列出宣告 `dsh.client` 的插件，全螢幕或
  小視窗以 WebView2 載入官方 Web UI，由官方 slot 邏輯渲染插件自定義界面；
  關閉視窗即釋放，主程式保持原生輕量
- 側邊欄對話搜尋
- 圖示欄（activity rail）：對話/插件/檔案/終端機/插件界面，設定與後端狀態在底部
- 思考強度拖拉滑桿（Codex 風），放開即向後端切換
- 實測記憶體：進程樹約 213MB（官方 Web UI 約 1.98GB）

## 使用

1. 先裝官方 [DeepSeek Harness](https://deepseek.com/en/harness)，並在裡面設定好模型 / API key
2. 安裝本程式（`DeepseekHarnessRust-0.6.0-Setup.exe`），安裝程式會偵測後端位置
3. 開啟後自動連接後端；模型清單就是你在官方 Harness 啟用的那些

後端偵測順序：安裝程式記錄的路徑 → 設定頁手動指定 →
`%LOCALAPPDATA%\Programs\DeepSeek Harness\resources\runtime\cli\bin\dsh.cmd` →
`%APPDATA%\npm\dsh.cmd` → Program Files → PATH 上的 `dsh`。

注意：ACP profile 與桌面版 profile 的 provider 設定是分開的
（`~/.dsh/profiles/<profile>/cordis.patch.yml`），憑證（`~/.dsh/.credentials.yaml`）則共用。
如果模型清單跟桌面版不一樣，是後端 profile 的設定差異，不是介面在造假。

## 自己編譯

需要 Rust stable：

```powershell
cargo build --release
# 產物：target\release\deepseek-harness-rust.exe
```

安裝程式需要 Inno Setup 6：

```powershell
ISCC installer\deepseek-harness-rust.iss
```

GitHub Actions workflow 在 `docs/workflow-build.yml`（需手動複製到 `.github/workflows/build.yml`），
push main 會編 exe + 安裝程式上傳 artifact，推 `v*` tag 另外發 Release。

## 後端整合測試

```sh
DSH_TEST_BIN=/path/to/dsh cargo test real_backend -- --ignored
```

對真實後端跑 initialize → session/list → session/new（模型清單）→
session/set_config_option（模型切換）。

## 為什麼不用 Tauri / Electron

因為問題就是網頁架構太胖。egui 是直接畫原生視窗，後端繼續用官方的，
這正是這個專案存在的理由。
