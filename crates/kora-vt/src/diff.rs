//! Inline Block Diff helper for comparing two `OSC 133` command execution outputs
//! inside `KoraShell` (e.g. comparing two `kubectl get pods` or `git status` runs).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOp {
    Equal,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub op: DiffOp,
    pub text: String,
}

/// Compute a clean line-oriented LCS diff between two command outputs (capped at 512 lines
/// per side so diffing stays `< 1ms` and bounded in RAM).
#[must_use]
pub fn diff_blocks(old_lines: &[String], new_lines: &[String]) -> Vec<DiffLine> {
    let a = &old_lines[..old_lines.len().min(512)];
    let b = &new_lines[..new_lines.len().min(512)];
    let n = a.len();
    let m = b.len();

    let mut dp = vec![vec![0u16; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            if a[i] == b[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }

    let mut out = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(DiffLine {
                op: DiffOp::Equal,
                text: a[i].clone(),
            });
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(DiffLine {
                op: DiffOp::Removed,
                text: a[i].clone(),
            });
            i += 1;
        } else {
            out.push(DiffLine {
                op: DiffOp::Added,
                text: b[j].clone(),
            });
            j += 1;
        }
    }
    while i < n {
        out.push(DiffLine {
            op: DiffOp::Removed,
            text: a[i].clone(),
        });
        i += 1;
    }
    while j < m {
        out.push(DiffLine {
            op: DiffOp::Added,
            text: b[j].clone(),
        });
        j += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_diff_identifies_added_and_removed_lines() {
        let a = vec!["pod-a Running".into(), "pod-b Running".into()];
        let b = vec!["pod-a Running".into(), "pod-b CrashLoop".into(), "pod-c Pending".into()];
        let diff = diff_blocks(&a, &b);
        assert!(diff.iter().any(|l| l.op == DiffOp::Removed && l.text.contains("pod-b Running")));
        assert!(diff.iter().any(|l| l.op == DiffOp::Added && l.text.contains("pod-b CrashLoop")));
        assert!(diff.iter().any(|l| l.op == DiffOp::Added && l.text.contains("pod-c Pending")));
    }
}
