# 專案地圖

GifWalker 1.0.1 是 Windows x64 的原生傳統中文桌面寵物程式，使用 Rust 與 Win32 API。程式只處理本機檔案、不收集遙測，設定與匯入的 GIF 都只保存在本機。

## 目錄結構

```text
GifWalker/
├─ Assets/
│  ├─ app.ico                 應用程式圖示（本專案原創，MIT）
│  └─ default-pet.gif         內建預設寵物 GIF（本專案原創，MIT）
├─ docs/
│  ├─ demo.gif                README 示意圖（說明用插圖）
│  └─ knowledge/
│     └─ project-map.md       本文件
├─ scripts/
│  └─ package.ps1             產生 dist 下的 Windows x64 發布壓縮檔與 SHA-256
├─ src/
│  ├─ main.rs                 程式入口與命令列分派
│  ├─ lib.rs                  模組宣告
│  ├─ app.rs                  主控制器、生命週期、設定套用與啟動選項
│  ├─ bridge.rs               介面與控制器之間的事件與資料型別
│  ├─ native.rs               Win32 事件、單一實例與螢幕資訊
│  ├─ profile.rs              設定檔、備份、受管理 GIF 複本
│  ├─ profile/settings.rs     設定結構、預設值與正規化
│  ├─ profile/startup.rs      選用的登入時啟動登錄項目
│  ├─ media.rs                GIF 載入、解碼佇列與角色狀態
│  ├─ gif_decode.rs           GIF 驗證、組合與縮放解碼
│  ├─ scale.rs                預乘 Alpha 重取樣與水平鏡射
│  ├─ motion.rs               桌面移動、游標跟隨與更新率節奏
│  ├─ render.rs               分層視窗繪製與失敗重試
│  ├─ overlay.rs              Win32 分層視窗、DPI 與高解析計時器
│  ├─ ui.rs                   設定視窗與分頁邏輯
│  ├─ ui/draw.rs              設定視窗自訂繪製與預覽
│  ├─ ui/picker.rs            自訂移動範圍選取
│  ├─ ui/tray.rs              系統匣圖示與選單
│  ├─ runner.rs               隱藏式預覽、探測與節奏測試工具
│  ├─ selftest.rs             隱藏式自我測試與報告
│  └─ json.rs                 CLI 診斷輸出格式
├─ tests/
│  └─ contract_tests.rs       解碼、節奏、CLI 與 UI 契約測試
├─ build.rs                   資源編譯與 Windows manifest 連結
├─ app.manifest               Per-Monitor V2 DPI、長路徑與相容性設定
├─ 資源腳本                   圖示與 manifest 資源
├─ Cargo.toml                 套件、二進位與相依設定
├─ Cargo.lock                 鎖定相依版本
├─ README.md                  繁體中文說明（預設）
├─ README.en.md               英文說明
├─ README.txt                 發布壓縮檔內的簡明雙語說明
├─ LICENSE                    MIT 授權
└─ THIRD-PARTY-NOTICES.txt    協力廠商授權與版權
```

## 執行流程

1. `main.rs` 解析命令列。沒有參數時進入一般模式；`--self-test PATH` 執行隱藏式自我測試；`--settings` 直接開啟設定；`--exit` 結束執行中的程式。
2. `app.rs` 建立單一實例、載入 `Profile`、取得螢幕與 DPI 資訊，並建立桌面與游標兩個角色。
3. `profile.rs` 從 `%LOCALAPPDATA%\GifWalker` 讀取 `settings.json`；若主要檔無效，嘗試 `settings.json.bak`，再退回預設值。
4. `media.rs` 在背景執行緒解碼 GIF。每個角色只有一個可取代的待處理請求，舊世代結果會被丟棄。
5. `render.rs` 依 `motion.rs` 計算的位置與更新節奏繪製分層視窗；重複失敗時暫停該角色並指數退避，另一個角色不受影響。
6. `ui.rs` 的設定視窗以草稿狀態即時預覽。`套用` 寫入設定，`取消` 回到上次儲存值；在目前設定分頁或點擊穿透關閉時的桌面寵物拖放 GIF，會立即套用並儲存。
7. 系統匣變更會直接提交，並同步到已開啟的設定視窗，不覆蓋其他未儲存的草稿欄位。

## 設定與資料

- 設定根目錄：`%LOCALAPPDATA%\GifWalker`
- `settings.json`：目前設定，UTF-8 JSON。
- `settings.json.bak`：上一份有效設定。
- `assets\`：依內容雜湊命名的受管理 GIF 複本。
- 匯入時先驗證 GIF 格式、畫布尺寸、畫格數與 20 MiB 上限，再寫入受管理複本。
- 原始 GIF 只會被讀取，不會被修改、移動或刪除。
- 寫入採同目錄暫存檔後原子置換，降低設定檔中斷損毀的風險。
- 設定路徑、原始檔與底層 I/O 錯誤不會寫入日誌。

## 角色與行為

### 桌面寵物

- 沿工作列或自訂水平區段移動，抵達邊界時反轉。
- 可設定角色高度、移動速度、水平範圍、垂直位移與是否在工作列裁切。
- 「原圖朝向」描述來源 GIF 面向；程式依實際移動方向決定是否水平鏡射。
- 暫停只停止移動，GIF 動畫繼續播放。
- 可開啟點擊穿透與永遠置頂；這兩項互不影響。

### 游標精靈

- 位置以游標為錨點，加上可調整的水平與垂直位移。
- 支援立即跟隨與平滑跟隨；平滑模式以延遲毫秒數計算時間常數。
- 可依水平移動方向翻轉，或固定朝向。
- 移動時依所在螢幕的更新率更新；游標靜止約 150 ms 後降到約 30 Hz。
- 可設定全螢幕時隱藏。

## 建置與發布

```powershell
cargo build --release --locked
cargo test --release --locked
```

- 需求：Rust 穩定版工具鏈、Windows MSVC C++ 建置工具與 Windows SDK。
- 產物：`target\release\GifWalker.exe`。
- 不需要啟用任何 Cargo feature。
- `build.rs` 使用 Windows SDK 資源編譯器編譯圖示與 manifest。
- 以 PowerShell 7 執行 `pwsh -NoProfile -File ./scripts/package.ps1`，會在 `dist\` 產生 `GifWalker-Windows-x64.zip` 與 `GifWalker-Windows-x64.zip.sha256`，壓縮檔只包含：
  - `GifWalker.exe`
  - `README.txt`
  - `LICENSE`
  - `THIRD-PARTY-NOTICES.txt`

## 診斷命令

- `GifWalker.exe --self-test PATH`：執行隱藏式自我測試並寫出報告。
- `GifWalker.exe --preview [PNG]`：輸出桌面與游標兩個分頁的預覽圖，不顯示視窗。
- `GifWalker.exe --probe INPUT OUTPUT [--no-hash]`：輸出 GIF 解碼資訊。
- `GifWalker.exe --live INPUT OUTPUT SECONDS moving|idle`：隱藏式更新節奏量測。
- `GifWalker.exe --exit`：結束執行中的程式。

## 設計約束

- 僅支援 Windows x64 與繁體中文介面。
- 只使用本機檔案、不收集遙測、不需要帳號。
- 所有 UI 與視窗操作都在主執行緒；GIF 解碼在背景執行緒。
- 設定變更採草稿／提交兩階段；系統匣切換與拖放則直接提交，拖放立即儲存、不受取消影響。
- 使用者資料與原始檔案路徑不得出現在公開文件或日誌。
- 若啟用有效置頂，桌面與游標角色在失去 Z 序時會自動回復置頂，且不得搶奪焦點。
