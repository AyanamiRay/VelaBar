# smooth-panel (`sp`)

**用 Rust 编写的高稳定 Debian 任务栏管理器，用来替代容易崩溃、卡死、失灵的 `gnome-panel`。**

在命令行交互、进程守护、配置管理和安装体验上深度参考了 [SmooAI/smooth](https://github.com/SmooAI/smooth) 的设计哲学：**单二进制、零外部 GUI C 库依赖、`sp` 短命令、分组帮助、动画启动自检、内核 `flock` 防多开、防假死自动拉起、以及无 Bug 的开机自启。**

---

## 为什么做它（解决 `gnome-panel` 的痛点）

| `gnome-panel` 常见 Bug | `smooth-panel` (`sp`) 的解决方式 |
| --- | --- |
| 小程序崩溃导致整条任务栏消失 | 内置纯状态机 **Supervisor**（参考 Smooth `supervisor.ts`）：崩溃后指数退避自动拉起（1s→2s→…→60s），连续健康 60s 自动重置计数 |
| 任务栏假死但进程还在 | Supervisor 定期通过本地 Unix Socket 探活，连续 2 次无响应自动终止并恢复 |
| 切换分辨率 / 外接显示器后任务栏错位或遮挡窗口 | 实时监听 X11 RandR 事件，自动重算几何与 `_NET_WM_STRUT_PARTIAL` 保留边距 |
| 开机自启偶发失败（比 Xorg 早启动）或出现两个重叠任务栏 | `--wait-display` 自动等待 X11 就绪 + 内核级 `flock` 文件锁，绝不竞态、绝不双开 |
| 重启任务栏后把第三方托盘程序一起带崩 | 退出/重启前自动将 XEmbed 托盘图标安全回挂（reparent）到 Root 窗口 |
| Debian 12/13 升级后 GTK/Wnck ABI 冲突 | **100% 纯 Rust**（`x11rb` + `tiny-skia` + `cosmic-text`），运行时仅依赖 `libc6`，零 GTK/Wnck 依赖 |
| 杀掉 `gnome-panel` 后被 `gnome-session` 强行拉回导致两个栏打架 | 提供无需 `sudo`、100% 可逆的 `sp gnome replace` / `sp gnome restore` |

---

## 核心功能

- **原生 X11 EWMH Dock 任务栏**：标准 `_NET_WM_WINDOW_TYPE_DOCK` + `_NET_WM_STRUT_PARTIAL` + 全工作区置顶（`0xFFFFFFFF`），自动为桌面窗口留出空间。
- **应用启动器（Apps）**：自动索引 `/usr/share/applications`、`~/.local/share/applications`、Flatpak 应用，支持中文 `Name[zh_CN]`、分类筛选、键盘实时模糊搜索（可把 Super 键绑定到 `sp launcher`）。
- **固定快捷应用**：支持 `sp pin add/rm/ls` 实时固定常用程序到任务栏左侧。
- **工作区切换器**：实时显示工作区数量、当前高亮、各工作区窗口指示，支持点击与滚轮切换。
- **窗口列表（Taskbar）**：显示窗口图标（`_NET_WM_ICON`）与标题（完整支持中文 CJK 字体渲染），左键聚焦/最小化，中键关闭，右键打开窗口操作菜单（聚焦、最小化/恢复、最大化、移至下一工作区、关闭）。
- **丝滑交互与动画体验（v0.2.0）**：
  - **60fps 缓动动画**：任务栏按钮悬停柔和过渡、弹窗滑入展开（预渲染防首帧黑闪）、Apps 启动器亚像素平滑滚动 + 滚动条、以及点击窗口外自动收起弹出层。
  - **丝滑悬停预览气泡（Hover Tooltip）**：200ms 防抖弹出，鼠标在图标间横向滑动时无缝插值平滑跟随，展示完整窗口标题、CPU/RAM 精确 GiB、网卡名、音量与电量详情。
  - **合成器感知 32-bit ARGB 透明圆角**：自动检测 `picom` / `metacity` / `compiz` 合成器，支持 `panel.opacity` 半透明与 `panel.floating` 悬浮圆角 Dock 风格；无合成器时自动无缝回退 24-bit 实色。
  - **多屏独立任务栏**：设置 `panel.monitor all` 自动为每块 RandR 显示器独立生成任务栏，可选 `panel.monitor_windows_only true` 按屏过滤窗口。
  - **空白处右键快捷菜单**：右键点击任务栏空白区域可直接切换顶部/底部、轮换主题、开启悬浮 Dock、刷新应用目录。
- **极致省电与防内存泄漏设计**：
  - Linux 原生 `poll(2)` 事件驱动主循环（空闲时 ≤1 次/秒唤醒，输入延迟 <0.5ms）。
  - 后台独立线程采样系统监控、音频音量与按目录 `mtime` 增量刷新的应用索引，主 UI 线程零阻塞。
  - 图标解码即下采样至 ≤32×32 并采用有界 LRU + `Arc` 共享，持久化复用 `Pixmap` 与 X11 Blit 缓冲，定期整理 `SwashCache`，长期运行内存曲线平直。
- **双协议系统托盘与内置状态模块**：
  - 同时原生支持 **D-Bus StatusNotifierItem (SNI / AppIndicator)** 与 **X11 XEmbed (`_NET_SYSTEM_TRAY_S0`)**，通吃新版 Clash Verge、Nextcloud、Telegram、Discord、Fcitx5、nm-applet、Flameshot 等。
  - CPU / 内存实时占用条（直读 `/proc`，零重型守护进程）。
  - 网络状态（Wi-Fi / 有线 / 离线）。
  - 音量控制（兼容 PipeWire `wpctl` / PulseAudio `pactl` / ALSA `amixer`，左键静音，滚轮调音量）。
  - 电量指示（台式机无电池自动隐藏）。
  - 时钟 + 点击展开实时月历与系统运行时间。
  - 电源与会话菜单（锁屏、挂起、注销、重启、关机、热重载配置、退出任务栏）。

---

## 极简安装（Debian）

### 方式一：直接下载 Release 的 Debian `.deb` 安装包（最省事）

从 [Releases](https://github.com/AyanamiRay/gnome-smooth-panel/releases/latest) 下载带版本号的 `.deb` 包：

```bash
curl -fLO https://github.com/AyanamiRay/gnome-smooth-panel/releases/download/v0.2.0/smooth-panel_0.2.0_amd64.deb
sudo apt install ./smooth-panel_0.2.0_amd64.deb

# 安装完成后以普通用户身份启用：
sp gnome replace
sp doctor
```

或直接一行脚本下载最新预编译版：

```bash
curl -fsSL https://raw.githubusercontent.com/AyanamiRay/gnome-smooth-panel/main/install.sh | sh -s -- --release --replace-gnome
```

### 方式二：源码一键脚本安装

```bash
git clone https://github.com/AyanamiRay/gnome-smooth-panel.git
cd gnome-smooth-panel
./install.sh --replace-gnome
```

这会自动完成：
1. 编译 release 单二进制并安装到 `~/.local/bin/smooth-panel`，同时建立短命令软链 `~/.local/bin/sp`。
2. 安全屏蔽 `gnome-panel` 自启并备份原状态（无需 `sudo`，随时可用 `sp gnome restore` 还原）。
3. 配置无 Bug 开机自启（XDG `Panel` 阶段自启 + systemd `graphical-session.target` 用户服务）。
4. 立即启动 `smooth-panel`。

如果只想安装但不动 `gnome-panel`：
```bash
./install.sh --autostart
```

### 方式三：本地自行构建 Debian `.deb` 安装包

```bash
bash scripts/build-deb.sh
sudo apt install ./dist/smooth-panel_0.2.0_amd64.deb
```

---

## 常用命令（Smooth 操作逻辑）

与 `SmooAI/smooth` (`th`) 保持一致的直觉化操作体验：

```bash
# 生命周期管理
sp up                              # 启动任务栏（带动画自检 + 崩溃/假死自动守护）
sp down                            # 彻底停止任务栏及整个进程树（绝无残留僵尸进程）
sp restart                         # 无损重启（不会杀死托盘程序）
sp status                          # 查看健康状态、分辨率、窗口数、开机自启与 gnome-panel 状态
sp status --json                   # 机器可读 JSON 输出
sp reload                          # 热重载配置

# Debian 替代 gnome-panel（无需 sudo，随时可逆）
sp gnome status                    # 检查 gnome-panel 状态
sp gnome replace                   # 安全屏蔽 gnome-panel 并启用 smooth-panel + 开机自启
sp gnome restore                   # 一键还原回原版 gnome-panel

# 开机自启管理
sp service install                 # 安装防竞态开机自启（自动配置 XDG Panel 阶段 + systemd user）
sp service status                  # 检查自启文件与 systemd 状态
sp service logs -f                 # 实时查看滚动日志
sp service uninstall               # 卸载开机自启

# 诊断与一键修复
sp doctor                          # 全面体检 X11、自启、锁文件、gnome-panel 冲突、字体与音频工具
sp doctor --fix                    # 自动修复可修复问题

# 强类型配置管理（修改后立即热生效，无需重启！）
sp settings list                   # 查看所有配置项及来源 [env]/[file]/[default]
sp settings set panel.position top # 立刻将任务栏切到屏幕顶部（top / bottom）
sp settings set panel.height 40    # 调整高度（24..=64）
sp settings set panel.theme nord   # 切换主题：smooth-dark / smooth-light / nord / catppuccin / debian-slate
sp settings set panel.floating true # 切换悬浮圆角 Dock 风格
sp settings set panel.opacity 92   # 合成器下调整透明度（50..=100）
sp settings set panel.monitor all  # 多显示器下每块屏独立显示任务栏
sp settings explain panel.position # 查看说明、允许值、环境变量名和热重载支持
sp settings unset panel.height     # 恢复默认值

# 日常任务栏操控
sp pin ls                          # 查看固定应用
sp pin add firefox-esr             # 固定应用到任务栏
sp pin rm firefox-esr              # 取消固定
sp launcher                        # 弹出/关闭应用启动器（建议在快捷键中绑定到 Super 键）
sp windows                         # 列出当前所有窗口
sp focus firefox                   # 按标题或类名聚焦窗口
sp workspace 2                     # 切换到第 2 个工作区

# 帮助与 AI 友好文档
sp --help                          # 分组高可读帮助
sp settings ai                     # 输出某子命令的纯 Markdown 指南
```

---

## 开机自启防 Bug 机制说明

Linux 桌面任务栏开机自启最常见的 4 个坑，本项目已从架构层面全部根治：

1. **登录竞态（`Cannot open display`）**：
   自启命令内置 `--wait-display`，自动扫描 `DISPLAY`、`/tmp/.X11-unix/X*` 和 `XAUTHORITY` 并耐心等待 Xorg 就绪（默认最长 30s），绝不因早启动几百毫秒而直接报错退出。
2. **错误挂载 `default.target` 导致 SSH 登录报错**：
   systemd 用户服务严格绑定在 `PartOf=graphical-session.target` 与 `WantedBy=graphical-session.target`，仅在图形会话启动；同时配合 `~/.config/autostart/smooth-panel.desktop`（标注 `X-GNOME-Autostart-Phase=Panel`），在 GNOME Flashback / XFCE / MATE / Openbox / LXDE 上全部原生可靠生效。
3. **双开重叠任务栏 / 断电残留 PID 锁死**：
   采用 Linux 内核级 `flock`（`File::try_lock`）。即使 XDG 和 systemd 同时触发，或用户重复执行 `sp up`，第二个进程会识别到活锁并静默返回 `0`；断电或异常退出后内核会自动释放锁，彻底告别“清理 stale pid 文件”。
4. **注销卡顿 90 秒**：
   当 X11 Display 断开（注销/关机）时，Supervisor 会检测显示服务是否存活，确认会话结束立即以退出码 `0` 优雅退出，绝不进入死循环重试拖慢关机。

> **关于 GNOME Wayland 提示**：Debian 的 `gnome-panel` 本身属于 X11（GNOME Flashback / Xorg）。如果你当前在登录界面选择的是默认 GNOME (Wayland)，请在登录界面右下角齿轮选择 **GNOME Flashback (Metacity)** 或 **Xorg** 桌面会话，即可获得原生 EWMH 边距保留与完整窗口管理体验。

---

## 开发与本地验证

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
bash scripts/verify-xvfb.sh     # 在无头 Xvfb 上做全链路端到端验证并生成截图
bash scripts/build-deb.sh       # 构建 Debian .deb 安装包
```

## 架构概览

- `crates/sp-core`：核心领域逻辑（强类型 `settings`、纯状态机 `supervisor`、内核 `single_instance` 锁、Unix Socket `ipc`、统一 `health` 探活、完整进程树终止 `proc_tree`、`.desktop` 解析、`telemetry`、无 sudo `gnome` 替换器、`service` 自启管理、滚动日志 `logfile`）。
- `crates/sp-panel`：纯 Rust X11 任务栏引擎（`x11rb` EWMH/RandR/Struts、XEmbed 系统托盘、`tiny-skia` 矢量渲染、`cosmic-text` 多语言/中文排版、浮动弹出层、事件主循环）。
- `crates/sp-cli`：统一命令行入口（`smooth-panel` / `sp`、分组帮助与双向同步测试、`ai` 文档生成器、动画启动器 `boot_ui`、Supervisor 宿主、`doctor` 自动诊断修复）。

## License

MIT
