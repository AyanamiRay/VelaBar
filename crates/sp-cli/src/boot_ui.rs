//! Animated Braille spinner boot cascade modeled directly on `SmooAI/smooth`'s `boot_ui.rs`.

use std::io::IsTerminal;
use std::time::Duration;

use anstream::println;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;

const SPINNER_TICK_MS: u64 = 80;
const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Render the branded teal->blue `smooth-panel` wordmark (Smooth Presence palette).
#[must_use]
pub fn wordmark() -> String {
    let text = "smooth-panel";
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len().max(1);
    let mut out = String::new();
    for (i, ch) in chars.into_iter().enumerate() {
        let t = i as f32 / (len.saturating_sub(1).max(1)) as f32;
        let r = (0.0 + t * 45.0) as u8;
        let g = (194.0 + t * (136.0 - 194.0)) as u8;
        let b = (184.0 + t * (255.0 - 184.0)) as u8;
        out.push_str(&format!("{}", ch.truecolor(r, g, b).bold()));
    }
    out
}

pub struct BootIndicator {
    mp: MultiProgress,
}

impl BootIndicator {
    #[must_use]
    pub fn new(action: &str) -> Self {
        println!();
        println!("  {} {} {}", "✻".cyan().bold(), wordmark(), action.bold());
        Self {
            mp: MultiProgress::new(),
        }
    }

    pub fn step(&self, label: &str) -> BootStep {
        let style = ProgressStyle::with_template("    {spinner:.cyan} {msg}")
            .expect("static spinner template")
            .tick_strings(SPINNER_FRAMES);

        let pb = self.mp.add(ProgressBar::new_spinner());
        pb.set_style(style);
        pb.set_message(format!("{label}…"));
        pb.enable_steady_tick(Duration::from_millis(SPINNER_TICK_MS));

        BootStep {
            bar: pb,
            label: label.to_string(),
        }
    }

    pub fn finish(self) {
        drop(self);
    }
}

pub struct BootStep {
    bar: ProgressBar,
    label: String,
}

impl BootStep {
    pub fn ok(self) {
        self.ok_detail(None);
    }

    pub fn ok_detail(self, detail: Option<&str>) {
        let msg = match detail {
            Some(d) => format!(
                "{} {} {}",
                "✓".green().bold(),
                self.label,
                format!("({d})").dimmed()
            ),
            None => format!("{} {}", "✓".green().bold(), self.label),
        };
        if std::io::stdout().is_terminal() {
            let style = ProgressStyle::with_template("    {msg}").expect("static finish template");
            self.bar.set_style(style);
            self.bar.finish_with_message(msg);
        } else {
            self.bar.finish_and_clear();
            println!("    {msg}");
        }
    }

    pub fn fail(self, reason: &str) {
        let msg = format!(
            "{} {} {} {}",
            "✗".red().bold(),
            self.label.red(),
            "—".dimmed(),
            reason.red()
        );
        if std::io::stdout().is_terminal() {
            let style = ProgressStyle::with_template("    {msg}").expect("static fail template");
            self.bar.set_style(style);
            self.bar.finish_with_message(msg);
        } else {
            self.bar.finish_and_clear();
            println!("    {msg}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_steps_complete_without_panic() {
        let ind = BootIndicator::new("booting");
        let s1 = ind.step("checking display");
        s1.ok_detail(Some(":0"));
        let s2 = ind.step("health check");
        s2.fail("simulated");
        ind.finish();
    }
}
