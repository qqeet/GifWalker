GifWalker 1.0.0 - Windows x64
================================

GifWalker 讓 GIF 沿著工作列散步，或跟著滑鼠游標移動。
介面僅提供繁體中文。程式只處理本機檔案、不需要帳號，也不上傳檔案。

執行
  1. 解壓縮後執行 GifWalker.exe。
  2. 雙擊系統匣圖示開啟設定。
  3. 選擇 GIF、即時預覽，按「套用」儲存；按「取消」回復上次儲存值。
  4. 也可把 .gif 拖到目前設定分頁，或拖到桌面上的寵物（需關閉點擊穿透），
     會立即套用並儲存，即使按「取消」也不會回復。
  5. 要結束程式可按系統匣「結束」，或執行 GifWalker.exe --exit。

設定
  位置：%LOCALAPPDATA%\GifWalker
  settings.json      目前設定
  settings.json.bak  上一份有效設定
  assets\            GifWalker 管理的 GIF 複本；原始檔不會被修改或刪除
  GIF 上限 20 MiB。

隱私
  程式只處理你明確選擇的本機檔案，不收集遙測、不需要帳號、不上傳 GIF 或設定。
  「登入時啟動」為選用項，只有明確啟用並套用後才會寫入目前使用者的啟動設定。

授權
  MIT License，Copyright (c) 2026 GifWalker contributors。
  預設寵物 GIF 與圖示為本專案原創，同為 MIT 授權。
  第三方元件與授權全文請見 THIRD-PARTY-NOTICES.txt。

------------------------------------------------------------

GifWalker 1.0.0 - Windows x64
================================

GifWalker walks a GIF along the taskbar or follows the mouse cursor.
The UI is Traditional Chinese only. The app works only with local files,
does not require an account, and does not upload files.

Run
  1. Extract the archive and run GifWalker.exe.
  2. Double-click the tray icon to open settings.
  3. Choose a GIF and preview changes live. Select Apply to save or Cancel
     to restore the last saved values.
  4. You can also drop a .gif onto the active settings tab, or onto the pet on
     the desktop when click-through is off; it applies and saves immediately,
     even if you later select Cancel.
  5. To quit, use Quit in the system tray, or run GifWalker.exe --exit.

Settings
  Location: %LOCALAPPDATA%\GifWalker
  settings.json      current settings
  settings.json.bak  previous valid settings
  assets\            managed GIF copies; originals are never modified or deleted
  GIF limit: 20 MiB.

Privacy
  The app works only with local files you explicitly choose, with no telemetry,
  no account, and no GIF or settings uploads.
  Start at sign-in is opt-in and writes the per-user startup entry only after
  you explicitly enable and apply it.

License
  MIT License, Copyright (c) 2026 GifWalker contributors.
  The default pet GIF and icon were created for this project under MIT.
  See THIRD-PARTY-NOTICES.txt for third-party components and full license texts.
