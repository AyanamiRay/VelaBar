//! Zero-heap-allocation static EN/ZH dictionary shared across all 12 Kora components.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    En,
    Zh,
}

impl Lang {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "zh_cn" | "chinese" => Self::Zh,
            _ => Self::En,
        }
    }

    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::En => Self::Zh,
            Self::Zh => Self::En,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MsgKey {
    Apps,
    SearchLauncher,
    SshQuickConnect,
    SystemMonitor,
    Network,
    Volume,
    Brightness,
    PowerProfile,
    CaffeineOn,
    CaffeineOff,
    PickColor,
    ScreencastActive,
    Notifications,
    DoNotDisturb,
    ClipboardHistory,
    PomodoroFocus,
    Today,
    PolkitPrompt,
    LockPrompt,
    UnlockFailed,
    AiAssistant,
    AiAskPlaceholder,
    AiSendToShell,
    AiRedactedBanner,
    ShotSelectRegion,
    ShotBlockedSensitive,
    SessionPowerMenu,
    DisplaySwitcher,
    PasteGuardTitle,
    ProdGuardWarning,
    ReadOnlyLocked,
    BroadcastActive,
    ReconnectingPaused,
}

#[must_use]
pub const fn tr(lang: Lang, key: MsgKey) -> &'static str {
    match (lang, key) {
        (Lang::En, MsgKey::Apps) => "Apps",
        (Lang::Zh, MsgKey::Apps) => "应用",
        (Lang::En, MsgKey::SearchLauncher) => "Search apps, @host, :clip, =calc, ?ai...",
        (Lang::Zh, MsgKey::SearchLauncher) => "搜索应用、@主机、:剪贴板、=计算、?提问...",
        (Lang::En, MsgKey::SshQuickConnect) => "SSH Quick Connect",
        (Lang::Zh, MsgKey::SshQuickConnect) => "SSH 极速连接",
        (Lang::En, MsgKey::SystemMonitor) => "System Monitor",
        (Lang::Zh, MsgKey::SystemMonitor) => "系统监控",
        (Lang::En, MsgKey::Network) => "Network",
        (Lang::Zh, MsgKey::Network) => "网络",
        (Lang::En, MsgKey::Volume) => "Volume",
        (Lang::Zh, MsgKey::Volume) => "音量",
        (Lang::En, MsgKey::Brightness) => "Brightness",
        (Lang::Zh, MsgKey::Brightness) => "亮度",
        (Lang::En, MsgKey::PowerProfile) => "Power Mode",
        (Lang::Zh, MsgKey::PowerProfile) => "电源档位",
        (Lang::En, MsgKey::CaffeineOn) => "Caffeine ON",
        (Lang::Zh, MsgKey::CaffeineOn) => "防息屏已开",
        (Lang::En, MsgKey::CaffeineOff) => "Caffeine OFF",
        (Lang::Zh, MsgKey::CaffeineOff) => "防息屏已关",
        (Lang::En, MsgKey::PickColor) => "Pick Screen Color",
        (Lang::Zh, MsgKey::PickColor) => "屏幕拾色器",
        (Lang::En, MsgKey::ScreencastActive) => "Screen Share Active (Safe-Guard ON)",
        (Lang::Zh, MsgKey::ScreencastActive) => "正在共享屏幕（投屏防社死已启用）",
        (Lang::En, MsgKey::Notifications) => "Notifications",
        (Lang::Zh, MsgKey::Notifications) => "通知中心",
        (Lang::En, MsgKey::DoNotDisturb) => "Do Not Disturb",
        (Lang::Zh, MsgKey::DoNotDisturb) => "勿扰模式",
        (Lang::En, MsgKey::ClipboardHistory) => "Clipboard History (RAM-only)",
        (Lang::Zh, MsgKey::ClipboardHistory) => "剪贴板历史（纯内存）",
        (Lang::En, MsgKey::PomodoroFocus) => "Focus Timer",
        (Lang::Zh, MsgKey::PomodoroFocus) => "专注倒计时",
        (Lang::En, MsgKey::Today) => "Today",
        (Lang::Zh, MsgKey::Today) => "今",
        (Lang::En, MsgKey::PolkitPrompt) => "Authentication Required",
        (Lang::Zh, MsgKey::PolkitPrompt) => "需要管理员授权",
        (Lang::En, MsgKey::LockPrompt) => "Enter password to unlock",
        (Lang::Zh, MsgKey::LockPrompt) => "请输入密码解锁",
        (Lang::En, MsgKey::UnlockFailed) => "Authentication failed",
        (Lang::Zh, MsgKey::UnlockFailed) => "密码校验失败",
        (Lang::En, MsgKey::AiAssistant) => "KoraAI",
        (Lang::Zh, MsgKey::AiAssistant) => "KoraAI 助手",
        (Lang::En, MsgKey::AiAskPlaceholder) => "Ask KoraAI (Esc to abort, Enter to send)...",
        (Lang::Zh, MsgKey::AiAskPlaceholder) => "向 KoraAI 提问（Esc 中断，Enter 发送）...",
        (Lang::En, MsgKey::AiSendToShell) => "Send to KoraShell",
        (Lang::Zh, MsgKey::AiSendToShell) => "填入 KoraShell",
        (Lang::En, MsgKey::AiRedactedBanner) => "Sensitive secrets auto-redacted before cloud send",
        (Lang::Zh, MsgKey::AiRedactedBanner) => "发送云端前已自动脱敏敏感凭据",
        (Lang::En, MsgKey::ShotSelectRegion) => "Drag to capture · Ctrl+P Pin · A Ask AI",
        (Lang::Zh, MsgKey::ShotSelectRegion) => "拖拽框选 · Ctrl+P 贴图 · A 识图提问",
        (Lang::En, MsgKey::ShotBlockedSensitive) => "Screenshot blocked while authentication/lock is active",
        (Lang::Zh, MsgKey::ShotBlockedSensitive) => "提权或锁屏期间禁止截屏",
        (Lang::En, MsgKey::SessionPowerMenu) => "Lock · Sleep · Reboot · Power Off · Logout",
        (Lang::Zh, MsgKey::SessionPowerMenu) => "锁屏 · 睡眠 · 重启 · 关机 · 注销",
        (Lang::En, MsgKey::DisplaySwitcher) => "Internal · External · Extend · Mirror",
        (Lang::Zh, MsgKey::DisplaySwitcher) => "仅内屏 · 仅外屏 · 扩展 · 镜像",
        (Lang::En, MsgKey::PasteGuardTitle) => "Multiline / High-Risk Paste Intercepted",
        (Lang::Zh, MsgKey::PasteGuardTitle) => "已拦截多行/高危剪贴板粘贴",
        (Lang::En, MsgKey::ProdGuardWarning) => "PROD DANGER: Confirm destructive command before executing",
        (Lang::Zh, MsgKey::ProdGuardWarning) => "生产高危拦截：请确认后再执行该命令",
        (Lang::En, MsgKey::ReadOnlyLocked) => "READ-ONLY LOCKED",
        (Lang::Zh, MsgKey::ReadOnlyLocked) => "窗格已只读锁定",
        (Lang::En, MsgKey::BroadcastActive) => "BROADCAST MODE",
        (Lang::Zh, MsgKey::BroadcastActive) => "广播输入模式",
        (Lang::En, MsgKey::ReconnectingPaused) => "RECONNECTING · Input paused",
        (Lang::Zh, MsgKey::ReconnectingPaused) => "正在重连 · 输入已暂停",
    }
}

#[must_use]
pub const fn calendar_weekdays(lang: Lang) -> [&'static str; 7] {
    match lang {
        Lang::En => ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"],
        Lang::Zh => ["一", "二", "三", "四", "五", "六", "日"],
    }
}
