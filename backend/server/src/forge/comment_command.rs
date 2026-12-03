//! Parser for `@eka-ci …` comment commands, shared by every forge
//! (GitHub PR comments, GitLab MR notes, Gitea PR comments).
//!
//! Only `@eka-ci merge [method|cancel]` is recognized. The mention must
//! be the first non-whitespace token of a line so prose mentions don't
//! trigger. Matching is case-insensitive; trailing tokens after the
//! method are ignored (permissive: typos still parse as merge).

/// A parsed comment command. New verbs can be added without breaking
/// callers since the enum is `#[non_exhaustive]`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommentCommand {
    /// `@eka-ci merge [method]` — queue an SHA-pinned merge.
    Merge { method: Option<MergeMethod> },
    /// `@eka-ci merge cancel` — withdraw a previously-issued merge.
    MergeCancel,
}

/// Merge method argument. Mirrors the three methods GitHub supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    /// Lowercase form used in DB storage and the GitHub API.
    pub fn as_str(self) -> &'static str {
        match self {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        }
    }
}

/// Bot handle (case-insensitive).
const BOT_MENTION: &str = "@eka-ci";

/// Parse a comment body for a supported `@eka-ci` command. Scans each
/// line for a leading mention and returns the first command it finds.
pub fn parse_comment_command(body: &str) -> Option<CommentCommand> {
    for line in body.lines() {
        if let Some(cmd) = parse_line(line) {
            return Some(cmd);
        }
    }
    None
}

fn parse_line(line: &str) -> Option<CommentCommand> {
    let trimmed = line.trim_start();
    let mut tokens = trimmed.split_whitespace();

    // First token: bot mention (case-insensitive).
    let mention = tokens.next()?;
    if !mention.eq_ignore_ascii_case(BOT_MENTION) {
        return None;
    }

    // Second token: command verb. Unknown verbs drop the whole comment.
    let verb = tokens.next()?.to_ascii_lowercase();
    if verb != "merge" {
        return None;
    }

    // Optional third token: method or `cancel`.
    match tokens.next() {
        None => Some(CommentCommand::Merge { method: None }),
        Some(arg) => {
            let arg_lc = arg.to_ascii_lowercase();
            match arg_lc.as_str() {
                "cancel" => Some(CommentCommand::MergeCancel),
                "merge" => Some(CommentCommand::Merge {
                    method: Some(MergeMethod::Merge),
                }),
                "squash" => Some(CommentCommand::Merge {
                    method: Some(MergeMethod::Squash),
                }),
                "rebase" => Some(CommentCommand::Merge {
                    method: Some(MergeMethod::Rebase),
                }),
                // Unknown argument → default merge (permissive).
                _ => Some(CommentCommand::Merge { method: None }),
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_merge_no_method() {
        assert_eq!(
            parse_comment_command("@eka-ci merge"),
            Some(CommentCommand::Merge { method: None })
        );
    }

    #[test]
    fn merge_squash() {
        assert_eq!(
            parse_comment_command("@eka-ci merge squash"),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Squash)
            })
        );
    }

    #[test]
    fn merge_rebase() {
        assert_eq!(
            parse_comment_command("@eka-ci merge rebase"),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Rebase)
            })
        );
    }

    #[test]
    fn merge_merge_explicit_method() {
        assert_eq!(
            parse_comment_command("@eka-ci merge merge"),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Merge)
            })
        );
    }

    #[test]
    fn merge_cancel() {
        assert_eq!(
            parse_comment_command("@eka-ci merge cancel"),
            Some(CommentCommand::MergeCancel)
        );
    }

    #[test]
    fn mention_is_case_insensitive() {
        assert_eq!(
            parse_comment_command("@Eka-CI merge"),
            Some(CommentCommand::Merge { method: None })
        );
    }

    #[test]
    fn method_is_case_insensitive() {
        assert_eq!(
            parse_comment_command("@eka-ci MERGE SQUASH"),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Squash)
            })
        );
    }

    #[test]
    fn leading_whitespace_ok() {
        assert_eq!(
            parse_comment_command("   @eka-ci merge"),
            Some(CommentCommand::Merge { method: None })
        );
    }

    #[test]
    fn mention_must_be_line_start() {
        // Mention inside a sentence is ignored; this prevents accidental
        // triggers from comments like "cc @eka-ci please help".
        assert_eq!(parse_comment_command("hey @eka-ci merge"), None);
    }

    #[test]
    fn works_on_multi_line_comment() {
        let body = "LGTM, ship it!\n@eka-ci merge squash\nthanks!";
        assert_eq!(
            parse_comment_command(body),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Squash)
            })
        );
    }

    #[test]
    fn first_matching_line_wins() {
        let body = "@eka-ci merge rebase\n@eka-ci merge cancel";
        assert_eq!(
            parse_comment_command(body),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Rebase)
            })
        );
    }

    #[test]
    fn no_mention_returns_none() {
        assert_eq!(parse_comment_command("merge this pr please"), None);
    }

    #[test]
    fn unknown_verb_returns_none() {
        assert_eq!(parse_comment_command("@eka-ci rebuild"), None);
    }

    #[test]
    fn unknown_method_falls_back_to_default_merge() {
        // We prefer permissive parsing so typos still queue a merge.
        assert_eq!(
            parse_comment_command("@eka-ci merge squashh"),
            Some(CommentCommand::Merge { method: None })
        );
    }

    #[test]
    fn trailing_tokens_after_method_are_ignored() {
        assert_eq!(
            parse_comment_command("@eka-ci merge squash please thanks"),
            Some(CommentCommand::Merge {
                method: Some(MergeMethod::Squash)
            })
        );
    }

    #[test]
    fn empty_comment_returns_none() {
        assert_eq!(parse_comment_command(""), None);
    }

    #[test]
    fn mention_only_returns_none() {
        assert_eq!(parse_comment_command("@eka-ci"), None);
    }

    #[test]
    fn merge_method_as_str_round_trip() {
        assert_eq!(MergeMethod::Merge.as_str(), "merge");
        assert_eq!(MergeMethod::Squash.as_str(), "squash");
        assert_eq!(MergeMethod::Rebase.as_str(), "rebase");
    }
}
