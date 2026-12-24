//! Clean uninstallation of the `untypo` binary and shell auto-launch hook blocks.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Opening marker comment emitted around the shell auto-launch snippet.
pub const HOOK_START_MARKER: &str = "# >>> untypo initialize >>>";
/// Closing marker comment emitted around the shell auto-launch snippet.
pub const HOOK_END_MARKER: &str = "# <<< untypo initialize <<<";

/// Marker pair written by releases up to v0.2.0, when the project was named `bosh`.
const BOSH_START_MARKER: &str = "# >>> bosh initialize >>>";
const BOSH_END_MARKER: &str = "# <<< bosh initialize <<<";

const LEGACY_LINE_1: &str = r#"if [ -t 0 ] && [ -t 1 ] && [ "${BOSH_PTY:-}" != "$(tty 2>/dev/null)" ] && command -v bosh >/dev/null 2>&1; then"#;
const LEGACY_LINE_2: &str = "exec bosh";
const LEGACY_LINE_3: &str = "fi";

const RC_FILES: &[&str] = &[".bashrc", ".bash_profile", ".profile"];

/// Options controlling `untypo uninstall`.
#[derive(Debug, Clone, Default)]
pub struct UninstallOptions {
    /// Report what would be modified or deleted without writing to disk.
    pub dry_run: bool,
    /// Skip stripping auto-launch hooks from shell RC files.
    pub keep_rc: bool,
}

/// Result summary returned by [`perform_uninstall`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallReport {
    /// RC files that had one or more `untypo` hook blocks removed (or would have in dry-run).
    pub cleaned_rc_files: Vec<PathBuf>,
    /// Binary paths deleted (or slated for deletion in dry-run).
    pub removed_binaries: Vec<PathBuf>,
    /// Informational notices (such as Homebrew ownership or active-session hints).
    pub notes: Vec<String>,
    /// Non-fatal errors encountered while cleaning files.
    pub errors: Vec<String>,
}

/// Removes canonical `# >>> untypo initialize >>>` ... `# <<< untypo initialize <<<`
/// blocks from an RC file string, along with the blocks and the v0.1 3-line
/// snippet left behind by releases published under the former name `bosh`.
///
/// Unclosed start markers (missing `# <<< untypo initialize <<<`) are preserved
/// untouched so manual edits are never truncated accidentally.
#[must_use]
pub fn strip_untypo_hooks(content: &str) -> (String, usize) {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut removed_blocks = 0_usize;
    let mut i = 0_usize;

    while let Some(&line) = lines.get(i) {
        let trimmed = strip_line_ending(line).trim();
        let end_marker = match trimmed {
            HOOK_START_MARKER => Some(HOOK_END_MARKER),
            BOSH_START_MARKER => Some(BOSH_END_MARKER),
            _ => None,
        };
        if let Some(end_marker) = end_marker {
            let mut end_idx = None;
            let mut j = i + 1;
            while let Some(&candidate) = lines.get(j) {
                if strip_line_ending(candidate).trim() == end_marker {
                    end_idx = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close_idx) = end_idx {
                removed_blocks += 1;
                trim_trailing_blank_pair(&mut out, lines.get(close_idx + 1).copied());
                i = close_idx + 1;
                continue;
            }
            // Unclosed marker block: keep intact.
            out.push(line);
            i += 1;
            continue;
        }

        if let (Some(&l2), Some(&l3)) = (lines.get(i + 1), lines.get(i + 2)) {
            if trimmed == LEGACY_LINE_1
                && strip_line_ending(l2).trim() == LEGACY_LINE_2
                && strip_line_ending(l3).trim() == LEGACY_LINE_3
            {
                removed_blocks += 1;
                trim_trailing_blank_pair(&mut out, lines.get(i + 3).copied());
                i += 3;
                continue;
            }
        }

        out.push(line);
        i += 1;
    }

    (out.concat(), removed_blocks)
}

fn strip_line_ending(line: &str) -> &str {
    line.trim_end_matches(['\r', '\n'])
}

fn is_blank_line(line: &str) -> bool {
    strip_line_ending(line).trim().is_empty()
}

fn trim_trailing_blank_pair(out: &mut Vec<&str>, next_line: Option<&str>) {
    if let Some(next) = next_line {
        if is_blank_line(next) && out.last().is_some_and(|prev| is_blank_line(prev)) {
            out.pop();
        }
    } else {
        while out.last().is_some_and(|prev| is_blank_line(prev)) {
            out.pop();
        }
    }
}

/// Cleans shell RC hooks and deletes the specified `untypo` binary targets.
#[must_use]
pub fn perform_uninstall(
    home_dir: Option<&Path>,
    binary_targets: &[PathBuf],
    opts: &UninstallOptions,
) -> UninstallReport {
    let mut report = UninstallReport::default();

    if !opts.keep_rc {
        if let Some(home) = home_dir {
            for rc_name in RC_FILES {
                let rc_path = home.join(rc_name);
                match fs::read_to_string(&rc_path) {
                    Ok(content) => {
                        let (updated, count) = strip_untypo_hooks(&content);
                        if count > 0 {
                            if opts.dry_run {
                                report.cleaned_rc_files.push(rc_path);
                            } else {
                                match write_preserving_symlink(&rc_path, &updated) {
                                    Ok(()) => report.cleaned_rc_files.push(rc_path),
                                    Err(err) => report.errors.push(format!(
                                        "failed to update {}: {err}",
                                        rc_path.display()
                                    )),
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => report
                        .errors
                        .push(format!("failed to read {}: {err}", rc_path.display())),
                }
            }
        }
    }

    let mut seen_targets = HashSet::new();
    for target in binary_targets {
        if !seen_targets.insert(target.clone()) {
            continue;
        }
        let target_str = target.to_string_lossy();
        if target_str.contains(HOMEBREW_KEG) {
            report.notes.push(
                "untypo appears to be managed by Homebrew; run `brew uninstall untypo` to remove the package."
                    .to_string(),
            );
            continue;
        }
        if fs::symlink_metadata(target).is_err() {
            continue;
        }
        if opts.dry_run {
            report.removed_binaries.push(target.clone());
        } else {
            match fs::remove_file(target) {
                Ok(()) => report.removed_binaries.push(target.clone()),
                Err(err) => report
                    .errors
                    .push(format!("failed to remove {}: {err}", target.display())),
            }
        }
    }

    report
}

/// Path fragment that identifies a binary installed by Homebrew.
const HOMEBREW_KEG: &str = "/Cellar/untypo/";

/// Follows Homebrew's `bin/untypo` link to the real file in the Cellar.
///
/// macOS reports the running executable as the link it was started from, so
/// without this the link would be deleted instead of being left to `brew`.
/// Any other path is returned unchanged.
fn resolve_homebrew_link(exe: PathBuf) -> PathBuf {
    match fs::canonicalize(&exe) {
        Ok(real) if real.to_string_lossy().contains(HOMEBREW_KEG) => real,
        _ => exe,
    }
}

fn write_preserving_symlink(path: &Path, content: &str) -> io::Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let perms = fs::metadata(&target).ok().map(|m| m.permissions());

    if let Some(parent) = target.parent() {
        let tmp_name = format!(
            ".{}.untypo_tmp.{}",
            target.file_name().and_then(|n| n.to_str()).unwrap_or("rc"),
            std::process::id()
        );
        let tmp_path = parent.join(tmp_name);
        if fs::write(&tmp_path, content.as_bytes()).is_ok() {
            if let Some(p) = perms {
                let _ = fs::set_permissions(&tmp_path, p);
            }
            if fs::rename(&tmp_path, &target).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(&tmp_path);
        }
    }

    fs::write(&target, content.as_bytes())
}

/// Runs the `untypo uninstall` CLI subcommand.
pub fn run_cli(args: &[String]) -> ExitCode {
    let mut opts = UninstallOptions::default();

    for arg in args {
        match arg.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--keep-rc" => opts.keep_rc = true,
            "-y" | "--yes" => {}
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("untypo uninstall: unknown option '{other}'");
                print_help();
                return ExitCode::FAILURE;
            }
        }
    }

    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let mut binary_targets = Vec::new();
    let current_exe = std::env::current_exe().ok();
    let current_canon = current_exe
        .as_deref()
        .and_then(|p| fs::canonicalize(p).ok());

    if let Some(exe) = current_exe {
        binary_targets.push(resolve_homebrew_link(exe));
    }

    if let Some(home) = home_dir.as_deref() {
        let local_bin = home.join(".local/bin/untypo");
        let is_matching_symlink = fs::symlink_metadata(&local_bin)
            .is_ok_and(|m| m.file_type().is_symlink())
            && current_canon
                .as_ref()
                .is_some_and(|canon| fs::canonicalize(&local_bin).is_ok_and(|c| c == *canon));

        if is_matching_symlink || (binary_targets.is_empty() && local_bin.exists()) {
            binary_targets.push(local_bin);
        }
    }

    let report = perform_uninstall(home_dir.as_deref(), &binary_targets, &opts);
    let verb_rc = if opts.dry_run {
        "would clean"
    } else {
        "cleaned"
    };
    let verb_bin = if opts.dry_run {
        "would remove"
    } else {
        "removed"
    };

    for rc in &report.cleaned_rc_files {
        println!("untypo uninstall: {verb_rc} shell hook in {}", rc.display());
    }
    for bin in &report.removed_binaries {
        println!("untypo uninstall: {verb_bin} binary {}", bin.display());
    }
    if report.cleaned_rc_files.is_empty()
        && report.removed_binaries.is_empty()
        && report.notes.is_empty()
        && report.errors.is_empty()
    {
        println!("untypo uninstall: nothing to remove.");
    }
    for note in &report.notes {
        println!("untypo uninstall: {note}");
    }
    for err in &report.errors {
        eprintln!("untypo uninstall: {err}");
    }

    if !opts.dry_run && std::env::var_os("UNTYPO_PTY").is_some() {
        println!(
            "untypo uninstall: current shell session is still running; run `exit` or `exec bash` to finish."
        );
    }

    if report.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_help() {
    println!(
        "Usage: untypo uninstall [OPTIONS]\n\n\
         Options:\n  \
           --dry-run   Show what would be removed without modifying files\n  \
           --keep-rc   Remove the binary without modifying shell RC files\n  \
           -y, --yes   Accepted for non-interactive scripts\n  \
           -h, --help  Show this help message"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("untypo_uninst_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(fs::create_dir_all(&dir).is_ok());
        dir
    }

    #[test]
    fn strips_marked_hook_block_at_end_and_in_middle() {
        let at_end = concat!(
            "export PATH=\"$HOME/.local/bin:$PATH\"\n",
            "\n",
            "# >>> untypo initialize >>>\n",
            "if [ -t 0 ] && [ -t 1 ]; then\n",
            "    exec untypo\n",
            "fi\n",
            "# <<< untypo initialize <<<\n",
        );
        let (cleaned_end, count_end) = strip_untypo_hooks(at_end);
        assert_eq!(count_end, 1);
        assert_eq!(cleaned_end, "export PATH=\"$HOME/.local/bin:$PATH\"\n");

        let in_middle = concat!(
            "alias ll='ls -la'\n",
            "\n",
            "# >>> untypo initialize >>>\n",
            "exec untypo\n",
            "# <<< untypo initialize <<<\n",
            "\n",
            "export EDITOR=vim\n",
        );
        let (cleaned_mid, count_mid) = strip_untypo_hooks(in_middle);
        assert_eq!(count_mid, 1);
        assert_eq!(cleaned_mid, "alias ll='ls -la'\n\nexport EDITOR=vim\n");
    }

    #[test]
    fn strips_legacy_readme_snippet() {
        let legacy = concat!(
            "PS1='\\w$ '\n",
            "if [ -t 0 ] && [ -t 1 ] && [ \"${BOSH_PTY:-}\" != \"$(tty 2>/dev/null)\" ] && command -v bosh >/dev/null 2>&1; then\n",
            "    exec bosh\n",
            "fi\n",
            "export LANG=en_US.UTF-8\n",
        );
        let (cleaned, count) = strip_untypo_hooks(legacy);
        assert_eq!(count, 1);
        assert_eq!(cleaned, "PS1='\\w$ '\nexport LANG=en_US.UTF-8\n");
    }

    #[test]
    fn strips_hook_block_written_under_former_name() {
        let former = concat!(
            "export A=1\n",
            "# >>> bosh initialize >>>\n",
            "exec bosh\n",
            "# <<< bosh initialize <<<\n",
            "export B=2\n",
        );
        let (cleaned, count) = strip_untypo_hooks(former);
        assert_eq!(count, 1);
        assert_eq!(cleaned, "export A=1\nexport B=2\n");

        let mismatched = concat!(
            "# >>> bosh initialize >>>\n",
            "exec bosh\n",
            "# <<< untypo initialize <<<\n",
        );
        assert_eq!(strip_untypo_hooks(mismatched), (mismatched.to_string(), 0));
    }

    #[test]
    fn leaves_unclosed_marker_and_unrelated_content_untouched() {
        let unclosed = concat!(
            "export FOO=1\n",
            "# >>> untypo initialize >>>\n",
            "exec untypo\n",
            "export BAR=2\n",
        );
        let (cleaned, count) = strip_untypo_hooks(unclosed);
        assert_eq!(count, 0);
        assert_eq!(cleaned, unclosed);
    }

    #[test]
    fn perform_uninstall_handles_dry_run_keep_rc_and_actual_removal() {
        let root = temp_test_dir("modes");
        let home = root.join("home");
        let bin = root.join("bin/untypo");
        assert!(fs::create_dir_all(&home).is_ok());
        assert!(fs::create_dir_all(root.join("bin")).is_ok());
        assert!(fs::write(&bin, b"fake-bin").is_ok());

        let bashrc = home.join(".bashrc");
        let original = concat!(
            "export A=1\n",
            "# >>> untypo initialize >>>\n",
            "exec untypo\n",
            "# <<< untypo initialize <<<\n",
        );
        assert!(fs::write(&bashrc, original).is_ok());

        let dry = perform_uninstall(
            Some(&home),
            std::slice::from_ref(&bin),
            &UninstallOptions {
                dry_run: true,
                keep_rc: false,
            },
        );
        assert_eq!(dry.cleaned_rc_files, vec![bashrc.clone()]);
        assert_eq!(dry.removed_binaries, vec![bin.clone()]);
        assert!(bin.exists());
        assert_eq!(fs::read_to_string(&bashrc).ok().as_deref(), Some(original));

        let keep_rc = perform_uninstall(
            Some(&home),
            std::slice::from_ref(&bin),
            &UninstallOptions {
                dry_run: false,
                keep_rc: true,
            },
        );
        assert_eq!(keep_rc.cleaned_rc_files, [] as [PathBuf; 0]);
        assert_eq!(keep_rc.removed_binaries, vec![bin.clone()]);
        assert!(!bin.exists());
        assert_eq!(fs::read_to_string(&bashrc).ok().as_deref(), Some(original));

        assert!(fs::write(&bin, b"fake-bin").is_ok());
        let actual = perform_uninstall(
            Some(&home),
            std::slice::from_ref(&bin),
            &UninstallOptions {
                dry_run: false,
                keep_rc: false,
            },
        );
        assert_eq!(actual.cleaned_rc_files, vec![bashrc.clone()]);
        assert_eq!(actual.removed_binaries, vec![bin.clone()]);
        assert_eq!(actual.errors, [] as [String; 0]);
        assert!(!bin.exists());
        assert_eq!(
            fs::read_to_string(&bashrc).ok().as_deref(),
            Some("export A=1\n")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn perform_uninstall_refuses_deleting_homebrew_cellar_binary() {
        let cellar_bin = PathBuf::from("/opt/homebrew/Cellar/untypo/0.2.0/bin/untypo");
        let report = perform_uninstall(None, &[cellar_bin], &UninstallOptions::default());
        assert_eq!(report.removed_binaries, [] as [PathBuf; 0]);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("brew uninstall untypo")));
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_link_is_left_for_brew_to_remove() {
        let root = temp_test_dir("brew_link");
        let keg_bin = root.join("Cellar/untypo/0.3.0/bin/untypo");
        let link = root.join("bin/untypo");
        assert!(fs::create_dir_all(root.join("Cellar/untypo/0.3.0/bin")).is_ok());
        assert!(fs::create_dir_all(root.join("bin")).is_ok());
        assert!(fs::write(&keg_bin, b"fake-bin").is_ok());
        assert!(std::os::unix::fs::symlink(&keg_bin, &link).is_ok());

        let target = resolve_homebrew_link(link.clone());
        let report = perform_uninstall(None, &[target], &UninstallOptions::default());

        assert_eq!(report.removed_binaries, [] as [PathBuf; 0]);
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("brew uninstall untypo")));
        assert!(fs::symlink_metadata(&link).is_ok());
        assert!(keg_bin.exists());

        // A link that has nothing to do with Homebrew is still ours to remove.
        let other_bin = root.join("other-untypo");
        let other_link = root.join("bin/other");
        assert!(fs::write(&other_bin, b"fake-bin").is_ok());
        assert!(std::os::unix::fs::symlink(&other_bin, &other_link).is_ok());
        assert_eq!(resolve_homebrew_link(other_link.clone()), other_link);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn perform_uninstall_preserves_symlinked_bashrc() {
        let root = temp_test_dir("symlink_rc");
        let home = root.join("home");
        let target_rc = root.join("dotfiles/bashrc");
        assert!(fs::create_dir_all(&home).is_ok());
        assert!(fs::create_dir_all(root.join("dotfiles")).is_ok());

        assert!(fs::write(
            &target_rc,
            "export KEEP=yes\n# >>> untypo initialize >>>\nexec untypo\n# <<< untypo initialize <<<\n",
        )
        .is_ok());

        let link_rc = home.join(".bashrc");
        assert!(std::os::unix::fs::symlink(&target_rc, &link_rc).is_ok());

        let report = perform_uninstall(Some(&home), &[], &UninstallOptions::default());
        assert_eq!(report.cleaned_rc_files, vec![link_rc.clone()]);
        assert!(fs::symlink_metadata(&link_rc).is_ok_and(|m| m.file_type().is_symlink()));
        assert_eq!(
            fs::read_to_string(&target_rc).ok().as_deref(),
            Some("export KEEP=yes\n")
        );

        let _ = fs::remove_dir_all(&root);
    }
}
