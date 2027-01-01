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
- **丝滑交互、高刷与美学体验（v0.3.0）**：
  - **高刷自适应物理动画**：自动读取显示器真实刷新率（60/120/144/240Hz），全部悬停、弹窗滑入/淡出、Tooltip 滑行、Launcher 平滑滚动、工作区胶囊滑动、窗口按钮平滑伸缩均采用刷新率无关的指数阻尼物理（$1 - e^{-k \cdot \Delta t}$）。
  - **多层柔光外阴影 + 玻璃顶部高光 + HiDPI 自动缩放**：自动读取 X11 `Xft.dpi`（或通过 `panel.scale` 手动指定），支持 2K/4K 屏无损分数缩放；32-bit ARGB 合成器下提供多层羽化柔光外阴影与 1px 玻璃高光线。
  - **智能自动隐藏（IntelliHide）**：支持 `panel.autohide = never | always | intellihide`，`intellihide` 仅在最大化或窗口遮挡任务栏时丝滑滑出，鼠标触碰屏幕边缘 2px 瞬间滑回。
  - **任务栏拖拽排序 & Launcher 中文拼音检索**：鼠标拖动任务栏窗口或固定应用图标即可直接调整顺序；Apps 启动器内置零依赖中文拼音首字母/全拼引擎，无需切换输入法敲 `hh` 搜「火狐浏览器」、敲 `zd` 搜「终端」。
  - **交互式丰富弹窗**：
    - **音量弹窗**：可拖动 0–150% 渐变滑块 + 静音开关 + 输出设备（PipeWire / PulseAudio Sink）一键切换；
    - **系统监控弹窗**：CPU / 内存实时折线图（Sparkline）+ 按需采样 Top 5 进程占用（关闭弹窗零额外 CPU）；
    - **网络弹窗**：Wi-Fi SSID / 有线接口 / IPv4 / 实时下载上传网速；
    - **增强日历弹窗**：上/下月翻页、一键回今天、ISO 周数与 2020–2040 农历/节气/节日显示；
    - **空白处右键实时预览菜单**：直接点击切换主题、自动隐藏、活跃指示样式（`underline | pill | dot`）、悬浮 Dock 与高度，实时看效果不关闭菜单。
- **极致内存占用与省电架构（v0.3.0）**：
  - **按需选择性字体加载**：启动时仅加载配置字体 + 首选 UI Sans + CJK Fallback + 等宽字体，避免全盘扫描 Debian 数百个字体文件（常驻内存大幅降低 8–20 MB）。
  - **零拷贝 MIT-SHM 1.2 + 局部脏矩形刷新**：纯安全 Rust（`#![forbid(unsafe_code)]`）通过 `memfd_create` + `shm::attach_fd` 零拷贝提交，仅刷新并传输变化的按钮区域；搭配 256 项 LRU 文本排版缓存，动画帧 CPU 下降约 80%。
  - **零轮询事件驱动**：XInput2 `XI_RawButtonPress` 实现 <1ms 零轮询点外关闭弹窗；无秒针时钟精确休眠至下一分钟整点；弹窗/Tooltip 关闭后自动释放离屏缓冲内存。
- **深度用户自定义（v0.3.0）**：
  - **`sp tui` 实时预览终端配置向导**：方向键调配置，任务栏实时热重载。
  - **自定义外部主题 & 单色覆盖**：支持 `~/.config/smooth-panel/themes/<name>.toml`（`sp theme export/use/list`）及 `theme.accent_start` / `theme.accent_end` / `theme.bar_bg` 覆盖。
  - **自由模块编排 & 自定义脚本小组件**：`panel.modules_left` / `panel.modules_center` / `panel.modules_right` 自由排布（如居中时钟），通过 `sp widget add` 添加任意 Shell 命令胶囊（天气、GPU 温度、Smooth 状态等）。
  - **双协议系统托盘**：原生支持 **D-Bus StatusNotifierItem (SNI / AppIndicator)** 与 **X11 XEmbed (`_NET_SYSTEM_TRAY_S0`)**，通吃 Clash Verge、Nextcloud、Telegram、Discord、Fcitx5、nm-applet、Flameshot 等。

---

## 极简安装（Debian）

### 方式一：直接下载 Release 的 Debian `.deb` 安装包（最省事）

从 [Releases](https://github.com/AyanamiRay/gnome-smooth-panel/releases/latest) 下载带版本号的 `.deb` 包：

```bash
curl -fLO https://github.com/AyanamiRay/gnome-smooth-panel/releases/download/v0.3.0/smooth-panel_0.3.0_amd64.deb
sudo apt install ./smooth-panel_0.3.0_amd64.deb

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
sudo apt install ./dist/smooth-panel_0.3.0_amd64.deb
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

# 强类型配置、实时 TUI、自定义主题与脚本小组件（全部热生效！）
sp tui                                # 打开交互式实时预览配置向导
sp theme list                         # 查看内置 + 自定义主题
sp theme export my-theme              # 导出自定义 TOML 主题模板
sp theme use my-theme                 # 立即切换主题
sp widget add gpu "echo 42C" --prefix "GPU " --interval 5
sp widget list                        # 查看自定义脚本小组件
sp settings list                      # 查看所有配置项及来源 [env]/[file]/[default]
sp settings set panel.position top    # 立刻将任务栏切到屏幕顶部（top / bottom）
sp settings set panel.autohide intellihide # 智能自动隐藏（never / always / intellihide）
sp settings set panel.indicator_style pill # 活跃窗口指示样式（underline / pill / dot）
sp settings set panel.floating true   # 切换悬浮圆角 Dock 风格
sp settings set panel.scale 1.5       # HiDPI 缩放（auto 或 0.75..3.0）
sp settings set panel.font_family "Inter"  # 自定义 UI 字体
sp settings set theme.accent_start "#ff79c6" # 单色覆盖强调色
sp settings set panel.modules_center clock   # 自由编排模块（如居中时钟）
sp settings set panel.monitor all     # 多显示器下每块屏独立显示任务栏
sp settings explain panel.autohide    # 查看说明、允许值、环境变量名和热重载支持
sp settings unset panel.height        # 恢复默认值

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
