//! Per-turn path prefix rewriting of tool arguments (`TurnOverrides::path_rewrites`).
//!
//! Applied by the runtime BEFORE the tool gate, the permission check and
//! execution. Purely lexical and fail-safe:
//!
//! * only absolute paths are touched; relative paths resolve against the
//!   session work dir as before;
//! * `.`/`..` are resolved lexically for MATCHING (never against the file
//!   system), so `/exp/../etc` is not treated as inside `/exp`;
//! * the rewritten value is a plain string handed to the same tool handlers as
//!   before, whose `path_security` checks (canonicalisation, symlink and
//!   work-dir containment) therefore run on the REWRITTEN path. A rewrite can
//!   never widen what a tool may touch; at worst it points a call somewhere
//!   `path_security` then rejects.
//!
//! Rewriting inside a free-form shell `command` is a convenience for the model
//! writing the original absolute path, not a security boundary: the command
//! guard of `execute_command` stays the authority.

use pipishrimp_protocol::PathRewrite;
use serde_json::Value;

/// Argument keys holding a path (mirrors `PATH_ARGUMENT_KEYS` of the desktop's
/// `experimentPathRewrite.ts`; `cwd` is the working directory of `execute_command`).
const PATH_KEYS: &[&str] = &[
    "path",
    "cwd",
    "file_path",
    "filePath",
    "workDir",
    "work_dir",
    "directory",
    "dir",
    "remotePath",
    "remoteWorkDir",
];

/// Rewrite the arguments of one tool call. Non-object arguments are returned
/// unchanged. Returns `None` when nothing changed.
pub fn rewrite_arguments(args: &Value, rules: &[PathRewrite]) -> Option<Value> {
    let obj = args.as_object()?;
    let rules: Vec<Rule> = rules.iter().filter_map(Rule::new).collect();
    if rules.is_empty() {
        return None;
    }
    let mut next = obj.clone();
    let mut changed = false;
    for key in PATH_KEYS {
        if let Some(Value::String(v)) = next.get(*key) {
            if let Some(r) = rules.iter().find_map(|rule| rule.rewrite_path(v)) {
                next.insert((*key).to_string(), Value::String(r));
                changed = true;
            }
        }
    }
    if let Some(Value::String(cmd)) = next.get("command") {
        let mut out = cmd.clone();
        for rule in &rules {
            out = rule.rewrite_embedded(&out);
        }
        if &out != cmd {
            next.insert("command".into(), Value::String(out));
            changed = true;
        }
    }
    changed.then_some(Value::Object(next))
}

/// Convenience over a serialized `ToolCall::arguments` string.
pub fn rewrite_arguments_str(arguments: &str, rules: &[PathRewrite]) -> Option<String> {
    if rules.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(arguments).ok()?;
    rewrite_arguments(&v, rules).map(|v| v.to_string())
}

struct Rule {
    from: Vec<String>,
    to_text: String,
    to: Vec<String>,
    except: Vec<Vec<String>>,
    win: bool,
}

fn is_win_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\'))
        || s.starts_with("\\\\")
}

/// Lexical components of an absolute path (`None` for relative paths).
/// `.` is dropped and `..` pops (never above the root).
fn components(path: &str, win: bool) -> Option<Vec<String>> {
    let p: String = if win {
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    let p = p.trim();
    let drive = win && is_win_path(path) && !path.starts_with("\\\\");
    if !(p.starts_with('/') || drive) {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    for (i, seg) in p.split('/').enumerate() {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            // Never pop the drive component of `C:/..`.
            if !(drive && out.len() == 1 && i > 0) {
                out.pop();
            }
            continue;
        }
        out.push(if win {
            seg.to_ascii_lowercase()
        } else {
            seg.to_string()
        });
    }
    Some(out)
}

fn is_prefix(prefix: &[String], whole: &[String]) -> bool {
    whole.len() >= prefix.len() && whole[..prefix.len()] == *prefix
}

impl Rule {
    fn new(r: &PathRewrite) -> Option<Self> {
        let win = is_win_path(&r.from) || is_win_path(&r.to);
        let from = components(&r.from, win)?;
        let to = components(&r.to, win)?;
        // An empty `from` would be the file system root: refuse, as a rewrite of
        // "everything" is never what a caller means. Identity rules do nothing.
        if from.is_empty() || from == to {
            return None;
        }
        let except = r.except.iter().filter_map(|e| components(e, win)).collect();
        let to_text = {
            let t = if win {
                r.to.replace('\\', "/")
            } else {
                r.to.clone()
            };
            let t = t.trim_end_matches('/').to_string();
            if t.is_empty() {
                "/".to_string()
            } else {
                t
            }
        };
        Some(Self {
            from,
            to_text,
            to,
            except,
            win,
        })
    }

    fn exempt(&self, comps: &[String]) -> bool {
        is_prefix(&self.to, comps) || self.except.iter().any(|e| is_prefix(e, comps))
    }

    /// The rewritten path, or `None` when this rule does not apply.
    fn rewrite_path(&self, value: &str) -> Option<String> {
        let comps = components(value, self.win)?;
        if !is_prefix(&self.from, &comps) || self.exempt(&comps) {
            return None;
        }
        // Keep the caller's casing of the remainder (only matching is case-folded on Windows).
        let rest = self.remainder_text(value);
        Some(join(&self.to_text, &rest))
    }

    /// Remainder after the `from` prefix, in the original spelling, with `.`/`..` resolved.
    fn remainder_text(&self, value: &str) -> Vec<String> {
        let p: String = if self.win {
            value.replace('\\', "/")
        } else {
            value.to_string()
        };
        let mut out: Vec<String> = Vec::new();
        for seg in p.trim().split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                s => out.push(s.to_string()),
            }
        }
        // `out` still includes the drive/`from` components; drop them.
        let drop = self.from.len();
        out.into_iter().skip(drop).collect()
    }

    fn rewrite_embedded(&self, text: &str) -> String {
        let source_prefix = self.source_prefix();
        if source_prefix.is_empty() || !text.contains(&source_prefix) {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while let Some(pos) = text[i..].find(&source_prefix) {
            let start = i + pos;
            let end = start + source_prefix.len();
            out.push_str(&text[i..start]);
            let before_ok = text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || "\"'`=:(;|&<>,{".contains(c));
            let after = text[end..].chars().next();
            let after_ok = after.is_none_or(|c| {
                c == '/' || c == '\\' || c.is_whitespace() || "\"'`);|&<>,}".contains(c)
            });
            let mut replaced = false;
            if before_ok && after_ok {
                let token_end = end
                    + text[end..]
                        .find(|c: char| c.is_whitespace() || "\"'`".contains(c))
                        .unwrap_or(text.len() - end);
                let token = &text[start..token_end];
                if let Some(comps) = components(token, self.win) {
                    if is_prefix(&self.from, &comps) && !self.exempt(&comps) {
                        out.push_str(&self.to_text);
                        replaced = true;
                    }
                }
            }
            if !replaced {
                out.push_str(&text[start..end]);
            }
            i = end;
        }
        out.push_str(&text[i..]);
        out
    }

    fn source_prefix(&self) -> String {
        // Original spelling is not kept; rebuild the textual prefix as users write it.
        // On unix this is "/a/b"; Windows paths are matched via `rewrite_path` only.
        if self.win {
            return String::new();
        }
        format!("/{}", self.from.join("/"))
    }
}

fn join(base: &str, rest: &[String]) -> String {
    let mut s = base.to_string();
    for seg in rest {
        if !s.ends_with('/') {
            s.push('/');
        }
        s.push_str(seg);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(from: &str, to: &str, except: &[&str]) -> PathRewrite {
        PathRewrite {
            from: from.into(),
            to: to.into(),
            except: except.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn rw(args: Value, rules: &[PathRewrite]) -> Value {
        rewrite_arguments(&args, rules).unwrap_or(args)
    }

    #[test]
    fn prefix_on_component_boundaries() {
        let r = [rule("/exp", "/iter/code", &[])];
        assert_eq!(rw(json!({"path":"/exp"}), &r), json!({"path":"/iter/code"}));
        assert_eq!(
            rw(json!({"path":"/exp/a/b.py"}), &r),
            json!({"path":"/iter/code/a/b.py"})
        );
        assert_eq!(
            rw(json!({"path":"/exp/"}), &r),
            json!({"path":"/iter/code"})
        );
        // Not a component match.
        assert_eq!(rw(json!({"path":"/exp2/a"}), &r), json!({"path":"/exp2/a"}));
        assert_eq!(
            rw(json!({"path":"/other/exp/a"}), &r),
            json!({"path":"/other/exp/a"})
        );
        // Relative paths are never touched.
        assert_eq!(rw(json!({"path":"exp/a"}), &r), json!({"path":"exp/a"}));
        assert_eq!(rw(json!({"path":"."}), &r), json!({"path":"."}));
        assert!(rewrite_arguments(&json!({"path":"/nope"}), &r).is_none());
    }

    #[test]
    fn all_path_keys_cwd_and_untouched_keys() {
        let r = [rule("/exp", "/code", &[])];
        let out = rw(
            json!({"cwd":"/exp/sub","file_path":"/exp/f","dir":"/exp","content":"/exp/not-a-path","pattern":"/exp/*"}),
            &r,
        );
        assert_eq!(out["cwd"], "/code/sub");
        assert_eq!(out["file_path"], "/code/f");
        assert_eq!(out["dir"], "/code");
        assert_eq!(out["content"], "/exp/not-a-path");
        assert_eq!(out["pattern"], "/exp/*");
        // Non-object arguments are left alone.
        assert!(rewrite_arguments(&json!("/exp/x"), &r).is_none());
        assert!(rewrite_arguments(&json!({"path": 3}), &r).is_none());
    }

    #[test]
    fn already_rewritten_and_exceptions_are_left_alone() {
        let r = [rule("/exp", "/iter/code", &["/exp/runs", "/iter"])];
        assert_eq!(
            rw(json!({"path":"/iter/code/a"}), &r),
            json!({"path":"/iter/code/a"})
        );
        assert_eq!(
            rw(json!({"path":"/exp/runs/3/log"}), &r),
            json!({"path":"/exp/runs/3/log"})
        );
        assert_eq!(
            rw(json!({"path":"/exp/runs"}), &r),
            json!({"path":"/exp/runs"})
        );
        assert_eq!(
            rw(json!({"path":"/exp/runs2/x"}), &r),
            json!({"path":"/iter/code/runs2/x"})
        );
        // Idempotent.
        let once = rw(json!({"path":"/exp/a"}), &r);
        assert_eq!(rw(once.clone(), &r), once);
    }

    #[test]
    fn dotdot_cannot_smuggle_a_path_into_or_out_of_the_rewrite() {
        let r = [rule("/exp", "/iter/code", &["/exp/runs"])];
        // Leaves /exp lexically: not rewritten (path_security then judges the original).
        assert_eq!(
            rw(json!({"path":"/exp/../etc/passwd"}), &r),
            json!({"path":"/exp/../etc/passwd"})
        );
        // Reaches /exp through `..`: rewritten onto the resolved remainder, never keeps `..` above `to`.
        assert_eq!(
            rw(json!({"path":"/foo/../exp/a"}), &r),
            json!({"path":"/iter/code/a"})
        );
        // Remainder `..` cannot climb above `to` textually: it is resolved before joining.
        assert_eq!(
            rw(json!({"path":"/exp/a/../../../etc/shadow"}), &r),
            json!({"path":"/exp/a/../../../etc/shadow"})
        );
        assert_eq!(
            rw(json!({"path":"/exp/a/../b"}), &r),
            json!({"path":"/iter/code/b"})
        );
        // Hopping through the exception dir does not dodge it.
        assert_eq!(
            rw(json!({"path":"/exp/x/../runs/1"}), &r),
            json!({"path":"/exp/x/../runs/1"})
        );
    }

    #[test]
    fn empty_or_identity_rules_do_nothing() {
        assert!(rewrite_arguments(&json!({"path":"/a"}), &[rule("", "/b", &[])]).is_none());
        assert!(rewrite_arguments(&json!({"path":"/a"}), &[rule("/", "/b", &[])]).is_none());
        assert!(rewrite_arguments(&json!({"path":"/a"}), &[rule("/a", "/a/", &[])]).is_none());
        assert!(rewrite_arguments(&json!({"path":"/a"}), &[rule("rel", "/b", &[])]).is_none());
        assert!(rewrite_arguments(&json!({"path":"/a"}), &[]).is_none());
    }

    #[test]
    fn embedded_command_paths() {
        let r = [rule("/exp", "/iter/code", &["/exp/runs"])];
        let out = rw(
            json!({"command":"cd /exp && python /exp/train.py --out /exp/runs/3 --x=/exp/y \"/exp/z w\""}),
            &r,
        );
        assert_eq!(
            out["command"],
            "cd /iter/code && python /iter/code/train.py --out /exp/runs/3 --x=/iter/code/y \"/iter/code/z w\""
        );
        // Not a path boundary / not our prefix.
        let out = rw(
            json!({"command":"ls /tmp/exp /exp2 /expx/a a/exp /iter/code/exp"}),
            &r,
        );
        assert_eq!(
            out["command"],
            "ls /tmp/exp /exp2 /expx/a a/exp /iter/code/exp"
        );
    }

    #[test]
    fn first_matching_rule_wins_for_paths() {
        let r = [rule("/a", "/x", &[]), rule("/a/b", "/y", &[])];
        assert_eq!(rw(json!({"path":"/a/b/c"}), &r), json!({"path":"/x/b/c"}));
    }

    #[test]
    fn windows_style_paths() {
        let r = [rule("C:\\exp", "C:\\iter\\code", &[])];
        assert_eq!(
            rw(json!({"path":"C:\\exp\\a.py"}), &r),
            json!({"path":"C:/iter/code/a.py"})
        );
        assert_eq!(
            rw(json!({"path":"c:/EXP/a"}), &r),
            json!({"path":"C:/iter/code/a"})
        );
        assert_eq!(
            rw(json!({"path":"C:\\expo\\a"}), &r),
            json!({"path":"C:\\expo\\a"})
        );
    }
}
