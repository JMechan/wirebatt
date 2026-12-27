# WireBatt

面向 Windows 10/11 的轻量级 Rust 无线外设电量管理常驻工具（无 `tokio`、无 WebView，单文件可执行程序）。

## 功能特性

- **多品牌协议适配（无厂商后台软件依赖）**：
  - **Compx 家族鼠标**：ATK 蜻蜓 A9 Plus（Nordic 54 / 64B）、ATK/VGN/Pulsar/Kysona/HECATE/HATOR（Nordic 52 / 17B，自动过滤非鼠标设备）
  - **Logitech（罗技）**：HID++ 2.0（`0x1004` / `0x1000` / `0x1001` / `0x1F20`）与 HID++ 1.0 回退（LIGHTSPEED / Unifying / Bolt 接收器、USB 有线、蓝牙 HID）
  - **Razer（雷蛇）**：90 字节 HID Feature Report（单设备鼠标/键盘与 HyperSpeed 双设备共享接收器）
  - **SteelSeries（赛睿）**：Arctis 1/7/7+/9/Pro/Nova Pro/Nova 5/Nova 7/GameBuds 无线耳机及 Aerox/Prime/Rival 无线鼠标
  - **Corsair（海盗船）**：Bragi / Slipstream 接收器子设备、Void 无线耳机及 Sabre V2 Pro（Compx）
  - **HyperX**：Cloud II/III/III S/Alpha/Alpha 2/Flight/Stinger Core 无线耳机及 Pulsefire Haste/Haste 2/Dart 无线鼠标
  - **手柄协议**：GameSir 九尾狐 / Tarantula Pro（SapJoy `0xFFA0`）、LeadJoy Xeno Pro（Vendor HID + XInput 兜底）、Sony DualShock 4 / DualSense / Edge（被动只读解析）
  - **标准蓝牙外设**：双通道融合（Windows 系统 PnP 经典蓝牙电量 + BLE GATT Battery Service `0x180F`/`0x2A19`）
- **轻量原生系统托盘**：左右键点击图标弹出菜单，展示设备类型、名称、连接方式（`2.4G` / `BT` / `BLE`）、电量与状态（充电 `⚡` / 休眠 `💤` / 未知 `--%`）；托盘图标采用自适应系统任务栏深浅主题的 64×64 抗锯齿环形电量进度条，中心显示当前最低电量设备类别图标，圆环颜色随电量阈值与充电状态动态变化。
- **动态分级与自适应兜底轮询**：常规间隔默认 `60s`（菜单可调并持久化），充电、休眠唤醒或热插拔后自动切至 `5s` 快速轮询；无在线设备或所有在线设备均为事件推送时自动拉长至低频兜底轮询。
- **休眠防抖与低电回差提醒**：休眠期间保留上次有效电量且不误报低电；电量低于阈值（默认 `20%`）弹出一次 Windows 原生 Toast 通知，充电或回升超过回差后重置。
- **事件驱动与开机自启**：Win32 接口过滤 `WM_DEVICECHANGE` + `WM_POWERBROADCAST` 唤醒刷新（同时覆盖托盘与 `--watch`），结合 WinRT 蓝牙 `DeviceWatcher` 与 BLE GATT `ValueChanged` 实时推送；支持托盘一键切换开机自启（`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
- **启动检查更新**：每次启动时通过 Win32 WinHTTP 检查 GitHub Releases 最新版本（无额外依赖、不受 API 限流影响），支持在托盘菜单中手动检查更新或开关「启动时检查更新」。

## 构建与运行

```powershell
# 构建 Release 单文件
cargo build --release

# 1. 硬件诊断模式（枚举本机 HID / 执行设备协议探针 / 扫描蓝牙 PnP+GATT / 扫描 XInput）
.\target\release\wirebatt.exe --diag --out diag.txt

# 2. 终端持续监控模式
.\target\release\wirebatt.exe --watch

# 3. 无黑框常驻系统托盘（默认）
.\target\release\wirebatt.exe
```

## 配置文件 (`config.toml`)

默认读取 `%APPDATA%\WireBatt\config.toml`（若与可执行文件同目录存在 `config.toml`，则优先启用便携模式）。完整配置示例见 [config.example.toml](config.example.toml)，支持直接添加 `[bluetooth]`（开关、忽略列表与设备类型覆盖）、`[update]`（启动时自动检查更新开关）、`[aliases]` 与 `[[custom_devices]]` 复用既有协议。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
