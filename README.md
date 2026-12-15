# GifWalker

**極簡的 Windows 桌寵工具，只做兩件事。**

讓喜歡的 GIF 沿著工作列散步，或跟著滑鼠游標移動。沒有額外的附加功能，解壓縮就能用。

[English](README.en.md)

![GifWalker 預設寵物示意圖](docs/demo.gif)

*示意圖為說明用插圖；實際介面僅提供繁體中文，適用於 Windows x64。*

## 功能

- 兩個分頁：**桌面寵物**與**游標精靈**，各自可選 GIF、調整大小與行為。
- **即時預覽**：調整設定時立即反映在畫面上；按 **套用** 儲存，按 **取消** 回復上次儲存值。
- **拖放套用**：把 `.gif` 拖到目前設定分頁，或拖到桌面上的寵物（需關閉點擊穿透），會立即套用並儲存；即使之後按 **取消** 也不會回復這次拖放結果。
- 桌面模式：沿工作列移動、自訂水平區段、垂直位移、貼齊工作列裁切、原圖朝向（左／右）。
- 游標模式：跟隨游標、立即或平滑跟隨與延遲、水平翻轉、全螢幕時隱藏、位移調整。
- **暫停只停移動**：桌面寵物的 GIF 動畫會繼續播放。
- 系統匣：開啟設定、切換桌面／游標、暫停移動、點擊穿透、永遠置頂、結束。
- **點擊穿透**與**永遠置頂**可個別開啟，桌面寵物不會搶走滑鼠點擊。
- **登入時啟動**為選用項，只有在你勾選並按套用後，才會寫入目前使用者的啟動設定。
- 游標更新率會依所在螢幕調整；游標靜止約 150 ms 後降到約 30 Hz，減少不必要的 CPU 使用。
- 桌面寵物與游標精靈會依各螢幕 DPI 自動縮放，大小與位移以主螢幕為基準。

## 系統需求

- Windows 10／11 x64。
- 不需安裝 .NET、Java 或額外執行階段；單一 `GifWalker.exe` 即可執行。
- GIF 檔案上限 20 MiB。

## 安裝與執行

1. 若本專案已提供 Releases，從 Releases 頁面下載 `GifWalker-Windows-x64.zip`。
2. 解壓縮後直接執行 `GifWalker.exe`。
3. 第一次啟動會使用內建的預設寵物 GIF；可從設定分頁選擇自己的 GIF。

發布壓縮檔內容只有：

- `GifWalker.exe`
- `README.txt`
- `LICENSE`
- `THIRD-PARTY-NOTICES.txt`

## 使用方式

- 雙擊系統匣圖示開啟設定。
- 在「桌面寵物」分頁調整角色高度、移動速度、範圍、垂直位移、裁切、朝向、點擊穿透與置頂。
- 在「游標精靈」分頁調整大小、跟隨模式、延遲、位移、翻轉與全螢幕隱藏。
- 將 GIF 拖到目前設定分頁，或拖到桌面上的寵物（需關閉點擊穿透），即可立即套用；也可用「選擇 GIF」後按「套用」。
- 按「取消」會回到上次儲存的設定；系統匣的切換仍會保留。拖放套用會立即儲存，不受「取消」影響。
- 要結束程式，可用系統匣的「結束」，或執行 `GifWalker.exe --exit`。

## 設定與檔案

- 設定位置：`%LOCALAPPDATA%\GifWalker`
- `settings.json`：目前設定；另有 `settings.json.bak` 作為上一份有效設定的備份。
- `assets\`：GifWalker 管理的 GIF 複本。原始檔案不會被修改或刪除。
- 匯入 GIF 時會建立受管理的複本；之後即使原始檔移動或刪除，已匯入的角色仍可載入。
- 若設定檔損毀，程式會嘗試以備份還原；無法還原時回到預設值。

## 隱私

- 程式只處理你明確選擇的本機檔案，不收集遙測、不需要帳號、不上傳 GIF 或設定。
- 只讀取你明確選擇的 GIF，並寫入上述本機設定資料夾。
- 「登入時啟動」只在你明確啟用並套用後，於 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 寫入啟動項目；關閉後會移除。

## 從原始碼建置

需求：Rust 穩定版工具鏈、Windows MSVC C++ 建置工具與 Windows SDK。打包腳本需以 PowerShell 7（`pwsh`）執行。

```powershell
cargo build --release --locked
cargo test --release --locked
```

- 產物：`target\release\GifWalker.exe`。
- 建置不需要啟用任何 Cargo feature。
- 隱藏式自我測試（會寫出報告，不顯示視窗）：

```powershell
.\target\release\GifWalker.exe --self-test .\self-test.txt
```

- 打包發布壓縮檔：

```powershell
pwsh -NoProfile -File ./scripts/package.ps1
```

腳本會在 `dist\` 產生 `GifWalker-Windows-x64.zip` 與 `GifWalker-Windows-x64.zip.sha256`，壓縮檔內容僅含 `GifWalker.exe`、`README.txt`、`LICENSE`、`THIRD-PARTY-NOTICES.txt`。

## 授權

本專案以 MIT 授權釋出，版權所有 2026 GifWalker contributors。詳見 [LICENSE](LICENSE)。內建的預設寵物 GIF 與應用程式圖示為本專案原創，同樣以 MIT 授權提供。協力廠商元件與授權全文見 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)。

## 專案文件

- [專案地圖](docs/knowledge/project-map.md)
- [English README](README.en.md)
