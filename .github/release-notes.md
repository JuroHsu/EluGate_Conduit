## EluGate Conduit v0.4.0

### What's new / 更新內容

- One tunnel can now hold several port forwards that share a single SSH connection, so several ports on the same host need only one sign-in. Existing tunnels are migrated automatically.
- Import and export the tunnel list as JSON (passwords are never exported).
- Search and sort the tunnel list.
- Confirm before "Stop all" in the main window and tray panel.
- Destination checks follow their own SSH channel and no longer open an extra connection to the destination service.
- Settings are saved more safely, with the last good copy kept for recovery.
- Windows: SSH processes are placed in the Job Object before they start running, so they always close with the app.
- Clearer page labels in place of command-style text.

- 一個通道可設定多組連接埠轉送，共用同一個 SSH 連線，同一主機的多個連接埠只需登入一次；既有通道會自動轉換。
- 通道清單可匯入／匯出為 JSON（不會匯出密碼）。
- 通道清單支援搜尋與排序。
- 主視窗與系統匣面板的「全部停止」會先確認。
- 目的地檢查改為追蹤自己的 SSH 通道，不再對目的地服務多開連線。
- 設定檔寫入更安全，並保留上一份正常設定以便復原。
- Windows：SSH 程序在開始執行前就加入 Job Object，關閉程式時一定會一併結束。
- 頁面說明改為易懂的文字，不再顯示指令樣式。

## Download / 下載安裝檔

| Platform / 平台 | File / 檔案 |
| --- | --- |
| Windows 64-bit (recommended / 建議) | `*_x64-setup.exe` — installer with a language selector / 可選擇語言的安裝程式 |
| Windows 64-bit MSI | `*_x64_zh-TW.msi` — Traditional Chinese / 繁體中文版 |
| macOS Apple Silicon + Intel | `*_universal.dmg` — universal application / 通用版應用程式 |
| Linux x64 | `.deb`, `.rpm`, `.AppImage` — built on Ubuntu 22.04 / 以 Ubuntu 22.04 建置 |

Expand **Assets** below to download an installer. **Source code (zip/tar.gz)**
contains source files, not an installer. `SHA256SUMS.txt` contains SHA-256 checksums
for the installer assets.

展開下方 **Assets** 下載安裝檔。**Source code (zip/tar.gz)** 是原始碼，
不是安裝程式。`SHA256SUMS.txt` 提供安裝檔的 SHA-256 校驗值。

### Requirements and signing / 系統需求與簽章

- Install an OpenSSH client. Windows also requires Microsoft Edge WebView2 Runtime.
- Linux requires WebKitGTK 4.1 and AppIndicator support; GNOME may need an AppIndicator extension. Make AppImage files executable before launching.
- Windows installers do not currently have a publisher code-signing certificate.
  Windows may show an unknown-publisher or reputation warning.
- The macOS app is ad-hoc signed, not Developer ID signed or notarized by Apple.
  macOS may block opening it. macOS behavior still needs end-to-end validation.
- These are early development builds; review the README's known limitations.

- 請安裝 OpenSSH 用戶端；Windows 另需 Microsoft Edge WebView2 Runtime。
- Linux 需要 WebKitGTK 4.1 與 AppIndicator 支援；GNOME 可能需要擴充功能。AppImage 請先加上執行權限。
- Windows 安裝檔目前沒有發行者程式碼簽章，可能出現未知發行者或信譽警告。
- macOS 目前僅使用 ad-hoc 簽章，尚無 Developer ID 簽章與 Apple 公證，
  系統可能阻擋開啟；macOS 行為仍待端到端驗證。
- 目前為早期開發版本，使用前請閱讀 README 的已知限制。

Released under the MIT License / 採 MIT 授權開源。

**伊露科技有限公司 Elu Technology Ltd.**  
[https://elu.com.tw/](https://elu.com.tw/) · [service@elu.com.tw](mailto:service@elu.com.tw)
