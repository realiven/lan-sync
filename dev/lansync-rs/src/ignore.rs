//! 忽略规则：Syncthing `.stignore` 常用子集，first-match-wins。
//!
//! - 逐条匹配，第一条命中生效；`!` 开头表示“不忽略”
//! - 不含 `/` 的模式匹配任意层级名称；前导 `/` 或含 `/` 按相对路径锚定
//! - `**` 跨层级，`*` 不跨 `/`，`?` 单字符
//! - 尾 `/` 只匹配目录；`#` 或 `//` 开头为注释；Windows 下大小写不敏感

use std::path::Path;

use regex::{Regex, RegexBuilder};

#[derive(Clone)]
struct Rule {
    negated: bool,
    dir_only: bool,
    anchored: bool,
    regex: Regex,
}

fn translate(pattern: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        out.push_str("(?:.*/)?");
                        i += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                if j < chars.len() && (chars[j] == '!' || chars[j] == '^') {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    out.push_str(r"\[");
                    i += 1;
                } else {
                    let body: String = chars[i + 1..j].iter().collect();
                    let body = if let Some(rest) = body.strip_prefix('!') {
                        format!("^{rest}")
                    } else {
                        body
                    };
                    out.push('[');
                    out.push_str(&body);
                    out.push(']');
                    i = j + 1;
                }
            }
            _ => {
                out.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }
    out
}

#[derive(Clone)]
pub struct IgnoreMatcher {
    rules: Vec<Rule>,
    max_bytes: u64,
    always_file: Regex,
}

impl IgnoreMatcher {
    pub fn new(patterns: &[String], max_file_size_mb: i64) -> Self {
        let always_file = RegexBuilder::new(
            r"(^|\.)lansync-(tmp|part)-\d+-[0-9a-f]{8}$|(^\.lansyncignore$)",
        )
        .case_insensitive(true)
        .build()
        .expect("regex");
        let mut rules = Vec::new();
        for raw in patterns {
            let text = raw.trim();
            if text.is_empty() || text.starts_with('#') || text.starts_with("//") {
                continue;
            }
            let mut text = text.to_string();
            let negated = text.starts_with('!');
            if negated {
                text = text[1..].trim().to_string();
            }
            if text.is_empty() {
                continue;
            }
            let dir_only = text.ends_with('/');
            if dir_only {
                text = text.trim_end_matches('/').to_string();
            }
            if text.is_empty() {
                continue;
            }
            let anchored = text.starts_with('/') || text.contains('/');
            let text = text.trim_start_matches('/');
            if text.is_empty() {
                continue;
            }
            let pattern = format!("^{}$", translate(text));
            let Ok(regex) = RegexBuilder::new(&pattern)
                .case_insensitive(cfg!(windows))
                .build()
            else {
                continue;
            };
            rules.push(Rule {
                negated,
                dir_only,
                anchored,
                regex,
            });
        }
        Self {
            rules,
            max_bytes: if max_file_size_mb > 0 {
                (max_file_size_mb as u64).saturating_mul(1024 * 1024)
            } else {
                0
            },
            always_file,
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    fn decide(&self, name: &str, relpath: &str, is_dir: bool) -> Option<bool> {
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let subject = if rule.anchored { relpath } else { name };
            if rule.regex.is_match(subject) {
                return Some(!rule.negated);
            }
        }
        None
    }

    pub fn ignored_dir(&self, name: &str, relpath: &str) -> bool {
        if name.eq_ignore_ascii_case(".lansync") {
            return true;
        }
        self.decide(name, &relpath.replace('\\', "/"), true)
            .unwrap_or(false)
    }

    pub fn ignored_file(&self, name: &str, relpath: &str, size: u64) -> bool {
        if self.always_file.is_match(name) {
            return true;
        }
        if self.max_bytes > 0 && size > self.max_bytes() {
            return true;
        }
        self.decide(name, &relpath.replace('\\', "/"), false)
            .unwrap_or(false)
    }

    /// 对端传来的整条路径判定：父目录命中目录规则时，子文件同样忽略。
    pub fn ignored_path(&self, relpath: &str, size: u64) -> bool {
        let norm = relpath.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return true;
        }
        for i in 1..parts.len() {
            let prefix = parts[..i].join("/");
            if self.ignored_dir(parts[i - 1], &prefix) {
                return true;
            }
        }
        self.ignored_file(parts[parts.len() - 1], &norm, size)
    }

    /// 目录路径判定：自身或任一父目录命中目录规则即忽略。
    pub fn ignored_dir_path(&self, relpath: &str) -> bool {
        let norm = relpath.replace('\\', "/");
        let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return true;
        }
        for i in 1..=parts.len() {
            let prefix = parts[..i].join("/");
            if self.ignored_dir(parts[i - 1], &prefix) {
                return true;
            }
        }
        false
    }
}

/// 读取共享根的可选 `.lansyncignore`（UTF-8/BOM），失败时按空规则处理。
pub fn read_ignore_file(path: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines()
        .map(|line| line.trim_end_matches(['\r', '\n']).to_string())
        .filter(|line| !line.trim().is_empty())
        .collect()
}

pub fn default_matcher(patterns: &[String], max_file_size_mb: i64) -> IgnoreMatcher {
    IgnoreMatcher::new(patterns, max_file_size_mb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matcher(patterns: &[&str]) -> IgnoreMatcher {
        IgnoreMatcher::new(
            &patterns.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            0,
        )
    }

    #[test]
    fn default_rules() {
        let m = matcher(&["*.tmp", ".git/", "Thumbs.db"]);
        assert!(m.ignored_file("a.tmp", "a.tmp", 1));
        assert!(m.ignored_file("Thumbs.db", "x/Thumbs.db", 1));
        assert!(m.ignored_dir(".git", "x/.git"));
        assert!(!m.ignored_file("a.txt", "a.txt", 1));
    }

    #[test]
    fn directory_rule_covers_children() {
        let m = matcher(&["build/"]);
        assert!(m.ignored_path("build/a/b.txt", 1));
        assert!(!m.ignored_path("src/build.txt", 1));
    }

    #[test]
    fn max_size() {
        let m = IgnoreMatcher::new(&[], 1);
        assert!(!m.ignored_file("a.bin", "a.bin", 1024 * 1024));
        assert!(m.ignored_file("b.bin", "b.bin", 1024 * 1024 + 1));
    }

    #[test]
    fn negation_first_match_wins() {
        let m = matcher(&["!keep.tmp", "*.tmp"]);
        assert!(!m.ignored_file("keep.tmp", "keep.tmp", 1));
        assert!(m.ignored_file("drop.tmp", "drop.tmp", 1));
    }

    #[test]
    fn anchored_rule() {
        let m = matcher(&["/root.txt"]);
        assert!(m.ignored_file("root.txt", "root.txt", 1));
        assert!(!m.ignored_file("root.txt", "sub/root.txt", 1));
    }

    #[test]
    fn nested_name_rule() {
        let m = matcher(&["*.log"]);
        assert!(m.ignored_file("a.log", "x/y/a.log", 1));
    }

    #[test]
    fn always_ignores_own_temp_files() {
        let m = matcher(&[]);
        assert!(m.ignored_file(".lansync-tmp-123-deadbeef", ".lansync-tmp-123-deadbeef", 1));
        assert!(m.ignored_file("report.lansync-tmp-123-deadbeef", "report.lansync-tmp-123-deadbeef", 1));
        assert!(!m.ignored_file("report.lansync-tmp.docx", "report.lansync-tmp.docx", 1));
        assert!(m.ignored_file(".lansyncignore", ".lansyncignore", 1));
        assert!(m.ignored_dir(".lansync", ".lansync"));
    }

    #[test]
    fn double_star_crosses_directories() {
        let m = matcher(&["docs/**/*.md"]);
        assert!(m.ignored_file("a.md", "docs/x/y/a.md", 1));
        assert!(m.ignored_file("a.md", "docs/a.md", 1));
    }

    #[test]
    fn ignore_file_strips_bom_and_keeps_negation() {
        let dir = crate::testutil::test_dir("ignore-file");
        let path = dir.join(".lansyncignore");
        std::fs::write(&path, "\u{feff}!keep.log\n*.log\n# 注释\n").unwrap();
        let rules = read_ignore_file(&path);
        assert_eq!(rules, vec!["!keep.log", "*.log", "# 注释"]);
        let m = IgnoreMatcher::new(&rules, 0);
        assert!(m.ignored_file("drop.log", "sub/drop.log", 1));
        assert!(!m.ignored_file("keep.log", "sub/keep.log", 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignored_dir_path_covers_self_and_children() {
        let m = matcher(&["build/", "docs/private/"]);
        assert!(m.ignored_dir_path("build"));
        assert!(m.ignored_dir_path("build/sub"));
        assert!(m.ignored_dir_path("docs/private"));
        assert!(!m.ignored_dir_path("docs"));
        assert!(!m.ignored_dir_path("docs/public"));
    }
}