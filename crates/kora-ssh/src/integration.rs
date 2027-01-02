//! Passive-only remote Shell Integration (`OSC 7` + `OSC 133`) snippets for `bash`, `zsh`,
//! and `fish`. NEVER auto-injected into remote SSH sessions; installed strictly on explicit
//! user action (`kshell host install-integration <host>`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
}

#[must_use]
pub const fn remote_shell_integration_snippet(shell: ShellKind) -> &'static str {
    match shell {
        ShellKind::Bash => {
            r#"# KoraShell OSC 7 & OSC 133 integration (passive opt-in)
__kora_precmd() {
  local ec=$?
  printf '\033]133;D;%s\007' "$ec"
  printf '\033]7;file://%s%s\007' "$HOSTNAME" "$PWD"
  printf '\033]133;A\007'
}
PROMPT_COMMAND="__kora_precmd${PROMPT_COMMAND:+;$PROMPT_COMMAND}"
PS0='\033]133;C\007'
"#
        }
        ShellKind::Zsh => {
            r#"# KoraShell OSC 7 & OSC 133 integration (passive opt-in)
__kora_precmd() {
  local ec=$?
  print -Pn "\e]133;D;${ec}\a"
  print -Pn "\e]7;file://${HOST}${PWD}\a"
  print -Pn "\e]133;A\a"
}
__kora_preexec() { print -Pn "\e]133;C\a"; }
precmd_functions+=(__kora_precmd)
preexec_functions+=(__kora_preexec)
"#
        }
        ShellKind::Fish => {
            r#"# KoraShell OSC 7 & OSC 133 integration (passive opt-in)
function __kora_prompt --on-event fish_prompt
  printf '\033]133;D;%s\007\033]7;file://%s%s\007\033]133;A\007' "$status" (hostname) "$PWD"
end
function __kora_preexec --on-event fish_preexec
  printf '\033]133;C\007'
end
"#
        }
    }
}
