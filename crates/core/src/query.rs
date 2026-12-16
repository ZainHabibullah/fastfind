//! Query language: parsing into an AST of compiled terms. See SPEC.md §7.
//!
//! ```text
//! query   := orterm (WS orterm)*        space = AND
//! orterm  := unary ('|' unary)*         | binds tighter:  a b|c == a AND (b OR c)
//! unary   := '!' unary | '(' query ')' | atom
//! atom    := [modifier:] (word | "quoted phrase")
//! ```
//!
//! Modifiers: `ext:` `path:` `folder:` `file:` `drive:` `regex:` `ww:` `case:`.
//! A term containing `\` matches the full path. In substring and whole-word
//! modes a term containing `*` or `?` is a glob over the whole name.

use memchr::memmem;
use regex::bytes::Regex;
use thiserror::Error;

use crate::text::fold_str;

/// How plain words are matched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Case-insensitive substring (default).
    #[default]
    Substring,
    /// Whole words only.
    WholeWord,
    /// Every word is a glob over the whole name.
    Glob,
    /// The whole query is one regular expression over the name.
    Regex,
    /// The whole query is a fuzzy pattern over the name (ranked).
    Fuzzy,
}

#[derive(Debug, Error)]
pub enum QueryError {
    #[error("invalid regex: {0}")]
    Regex(#[from] regex::Error),
    #[error("syntax error: {0}")]
    Syntax(String),
}

/// What a text term is matched against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Name,
    Path,
}

/// A glob compiled to literal parts (fast path) or a regex (when `?` is used).
#[derive(Clone, Debug)]
pub enum Glob {
    /// Pattern split on `*`. Matches if the name starts with the first part,
    /// ends with the last and contains the middle parts in order.
    Parts(Vec<Vec<u8>>),
    Regex(Regex),
}

impl Glob {
    /// `pattern` must already be folded if matched against folded names.
    pub fn compile(pattern: &str) -> Result<Self, QueryError> {
        if !pattern.contains('?') {
            return Ok(Glob::Parts(
                pattern.split('*').map(|p| p.as_bytes().to_vec()).collect(),
            ));
        }
        let mut re = String::from("^");
        for c in pattern.chars() {
            match c {
                '*' => re.push_str("(?s-u:.)*"),
                '?' => re.push_str("(?s:.)"),
                c => re.push_str(&regex::escape(c.encode_utf8(&mut [0u8; 4]))),
            }
        }
        re.push('$');
        Ok(Glob::Regex(Regex::new(&re)?))
    }

    pub fn is_match(&self, s: &[u8]) -> bool {
        match self {
            Glob::Regex(r) => r.is_match(s),
            Glob::Parts(parts) => {
                let (Some(first), Some(last)) = (parts.first(), parts.last()) else {
                    return true;
                };
                if parts.len() == 1 {
                    return s == first.as_slice();
                }
                if s.len() < first.len() + last.len() || !s.starts_with(first) || !s.ends_with(last)
                {
                    return false;
                }
                let mut rest = &s[first.len()..s.len() - last.len()];
                for mid in &parts[1..parts.len() - 1] {
                    match memmem::find(rest, mid) {
                        Some(at) => rest = &rest[at + mid.len()..],
                        None => return false,
                    }
                }
                true
            }
        }
    }

    /// Longest literal that every match must contain (for the driver scan).
    fn literal(&self) -> Option<&[u8]> {
        match self {
            Glob::Parts(p) => p
                .iter()
                .max_by_key(|x| x.len())
                .map(Vec::as_slice)
                .filter(|l| !l.is_empty()),
            Glob::Regex(_) => None,
        }
    }
}

/// A compiled leaf of the query.
#[derive(Clone, Debug)]
pub enum Term {
    /// Substring of the name. `needle` is folded unless `case_sensitive`.
    Substring {
        needle: Vec<u8>,
        case_sensitive: bool,
    },
    /// Whole-word match on the (folded unless case-sensitive) name.
    WholeWord {
        needle: Vec<u8>,
        case_sensitive: bool,
    },
    /// Glob over the whole name (folded unless case-sensitive).
    Glob { glob: Glob, case_sensitive: bool },
    /// Regex over the original name.
    /// Regex over the original name. `lits`: folded literals of which every
    /// match contains at least one (for the driver scan), if extractable.
    Regex {
        re: Regex,
        lits: Option<Vec<Vec<u8>>>,
    },
    /// Folded substring of the full path. `id` indexes per-volume state.
    Path { needle: Vec<u8>, id: usize },
    /// Extension (folded, without the dot) is one of these.
    Ext(Vec<Vec<u8>>),
    /// Directory (`true`) or file (`false`).
    IsDir(bool),
    /// Volume is one of these drive letters (upper case).
    Drive(Vec<char>),
}

impl Term {
    /// Folded literals of which every matching name contains at least one.
    pub fn name_literals(&self) -> Option<Vec<Vec<u8>>> {
        match self {
            Term::Regex { lits, .. } => lits.clone(),
            other => other.name_literal().map(|l| vec![l]),
        }
    }

    /// True if a folded name containing this term's literal always matches
    /// the term (so the driver scan need not re-check it).
    pub fn implied_by_literal(&self) -> bool {
        matches!(
            self,
            Term::Substring {
                case_sensitive: false,
                ..
            }
        )
    }

    /// A folded byte string every matching name must contain, if any.
    pub fn name_literal(&self) -> Option<Vec<u8>> {
        match self {
            Term::Substring {
                needle,
                case_sensitive,
            }
            | Term::WholeWord {
                needle,
                case_sensitive,
            } => {
                let folded = if *case_sensitive {
                    fold_str(&String::from_utf8_lossy(needle)).into_bytes()
                } else {
                    needle.clone()
                };
                Some(folded).filter(|n| !n.is_empty())
            }
            Term::Glob {
                glob,
                case_sensitive,
            } => {
                let lit = glob.literal()?;
                Some(if *case_sensitive {
                    fold_str(&String::from_utf8_lossy(lit)).into_bytes()
                } else {
                    lit.to_vec()
                })
            }
            Term::Ext(exts) if exts.len() == 1 => {
                let mut v = b".".to_vec();
                v.extend_from_slice(&exts[0]);
                Some(v)
            }
            _ => None,
        }
    }
}

/// Compiles `compiled` (the pattern with any `(?i)` prefix) and extracts
/// driver literals from `raw` (the user's pattern).
fn regex_term(raw: &str, compiled: &str) -> Result<Term, QueryError> {
    let re = Regex::new(compiled)?;
    Ok(Term::Regex {
        re,
        lits: regex_literals(raw),
    })
}

/// Folded literals such that every match of `pattern` contains one of them:
/// the better of its prefix and suffix literal sets, if finite and non-empty.
fn regex_literals(pattern: &str) -> Option<Vec<Vec<u8>>> {
    use regex_syntax::hir::literal::{ExtractKind, Extractor};
    let hir = regex_syntax::ParserBuilder::new()
        .build()
        .parse(pattern)
        .ok()?;
    let mut best: Option<Vec<Vec<u8>>> = None;
    for kind in [ExtractKind::Prefix, ExtractKind::Suffix] {
        let seq = Extractor::new().kind(kind).extract(&hir);
        let Some(lits) = seq.literals() else { continue };
        if lits.is_empty() || lits.len() > 16 || lits.iter().any(|l| l.as_bytes().is_empty()) {
            continue;
        }
        let mut folded: Vec<Vec<u8>> = lits
            .iter()
            .map(|l| fold_str(&String::from_utf8_lossy(l.as_bytes())).into_bytes())
            .collect();
        folded.sort();
        folded.dedup();
        let score =
            |v: &Vec<Vec<u8>>| v.iter().map(Vec::len).min().unwrap_or(0) * 4 / v.len().clamp(1, 4);
        if best.as_ref().is_none_or(|b| score(&folded) > score(b)) {
            best = Some(folded);
        }
    }
    best
}

/// Query AST.
#[derive(Clone, Debug)]
pub enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Term(Term),
    /// Matches everything (empty query).
    All,
}

/// A parsed, compiled query.
#[derive(Clone, Debug)]
pub struct Query {
    pub(crate) root: Node,
    pub(crate) mode: Mode,
    pub(crate) path_terms: usize,
    pub(crate) fuzzy: Option<String>,
}

impl Query {
    /// Parses `input` in `mode`. `case_sensitive` sets the default for plain
    /// words (the `case:` modifier turns it on per term).
    pub fn parse(input: &str, mode: Mode, case_sensitive: bool) -> Result<Self, QueryError> {
        if input.len() > MAX_QUERY_BYTES {
            return Err(QueryError::Syntax(format!(
                "query longer than {MAX_QUERY_BYTES} bytes"
            )));
        }
        match mode {
            Mode::Regex => {
                let pat = if case_sensitive {
                    input.to_string()
                } else {
                    format!("(?i){input}")
                };
                let root = if input.is_empty() {
                    Node::All
                } else {
                    Node::Term(regex_term(input, &pat)?)
                };
                Ok(Query {
                    root,
                    mode,
                    path_terms: 0,
                    fuzzy: None,
                })
            }
            Mode::Fuzzy => Ok(Query {
                root: Node::All,
                mode,
                path_terms: 0,
                fuzzy: Some(input.to_string()).filter(|s| !s.trim().is_empty()),
            }),
            _ => {
                let tokens = tokenize(input)?;
                let mut p = Parser {
                    tokens,
                    pos: 0,
                    mode,
                    case_sensitive,
                    path_terms: 0,
                    depth: 0,
                };
                let root = p.parse_and()?;
                if p.pos != p.tokens.len() {
                    return Err(QueryError::Syntax("unbalanced ')'".into()));
                }
                Ok(Query {
                    root,
                    mode,
                    path_terms: p.path_terms,
                    fuzzy: None,
                })
            }
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn root(&self) -> &Node {
        &self.root
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    /// A word, with its modifier (if any) and whether it was quoted.
    Word {
        modifier: Option<String>,
        text: String,
        quoted: bool,
    },
    Or,
    Not,
    Open,
    Close,
}

const MODIFIERS: [&str; 8] = [
    "ext", "path", "folder", "file", "drive", "regex", "ww", "case",
];

fn tokenize(input: &str) -> Result<Vec<Tok>, QueryError> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            c if c.is_whitespace() => i += 1,
            '|' => {
                out.push(Tok::Or);
                i += 1;
            }
            '!' => {
                out.push(Tok::Not);
                i += 1;
            }
            '(' => {
                out.push(Tok::Open);
                i += 1;
            }
            ')' => {
                out.push(Tok::Close);
                i += 1;
            }
            _ => {
                // A word, possibly `modifier:` followed by a word or quoted phrase.
                let mut modifier = None;
                let start = i;
                let mut j = i;
                while j < chars.len() && chars[j].is_ascii_alphabetic() {
                    j += 1;
                }
                if j < chars.len() && chars[j] == ':' {
                    let m: String = chars[start..j]
                        .iter()
                        .collect::<String>()
                        .to_ascii_lowercase();
                    if MODIFIERS.contains(&m.as_str()) {
                        modifier = Some(m);
                        i = j + 1;
                    }
                }
                let (text, quoted) = if i < chars.len() && chars[i] == '"' {
                    let close = chars[i + 1..]
                        .iter()
                        .position(|&c| c == '"')
                        .ok_or_else(|| QueryError::Syntax("unterminated quote".into()))?;
                    let t: String = chars[i + 1..i + 1 + close].iter().collect();
                    i += close + 2;
                    (t, true)
                } else {
                    let s = i;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], '|' | '(' | ')')
                    {
                        i += 1;
                    }
                    (chars[s..i].iter().collect(), false)
                };
                out.push(Tok::Word {
                    modifier,
                    text,
                    quoted,
                });
            }
        }
    }
    Ok(out)
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
    mode: Mode,
    case_sensitive: bool,
    path_terms: usize,
    /// Current nesting of `!` and `(`.
    depth: usize,
}

/// Deepest nesting of `!` and `(` accepted. The parser and the evaluator
/// recurse once per level, so this bounds their stack use.
const MAX_DEPTH: usize = 64;
/// Longest query accepted, in bytes.
const MAX_QUERY_BYTES: usize = 8192;

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn parse_and(&mut self) -> Result<Node, QueryError> {
        let mut items = Vec::new();
        while let Some(t) = self.peek() {
            if *t == Tok::Close {
                break;
            }
            if *t == Tok::Or {
                // A stray `|` (e.g. leading or doubled) is ignored.
                self.pos += 1;
                continue;
            }
            items.push(self.parse_or()?);
        }
        Ok(match items.len() {
            0 => Node::All,
            1 => items.pop().unwrap_or(Node::All),
            _ => Node::And(items),
        })
    }

    fn parse_or(&mut self) -> Result<Node, QueryError> {
        let mut items = vec![self.parse_unary()?];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            match self.peek() {
                None | Some(Tok::Close) | Some(Tok::Or) => break,
                _ => items.push(self.parse_unary()?),
            }
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap_or(Node::All)
        } else {
            Node::Or(items)
        })
    }

    fn parse_unary(&mut self) -> Result<Node, QueryError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(QueryError::Syntax(format!(
                "nested more than {MAX_DEPTH} levels deep"
            )));
        }
        let node = self.parse_unary_inner();
        self.depth -= 1;
        node
    }

    fn parse_unary_inner(&mut self) -> Result<Node, QueryError> {
        match self.tokens.get(self.pos).cloned() {
            Some(Tok::Not) => {
                self.pos += 1;
                if self.peek().is_none() {
                    return Ok(Node::All);
                }
                Ok(Node::Not(Box::new(self.parse_unary()?)))
            }
            Some(Tok::Open) => {
                self.pos += 1;
                let inner = self.parse_and()?;
                if self.peek() != Some(&Tok::Close) {
                    return Err(QueryError::Syntax("missing ')'".into()));
                }
                self.pos += 1;
                Ok(inner)
            }
            Some(Tok::Word {
                modifier,
                text,
                quoted,
            }) => {
                self.pos += 1;
                self.word(modifier.as_deref(), &text, quoted)
            }
            Some(Tok::Close) | Some(Tok::Or) | None => {
                Err(QueryError::Syntax("expected a term".into()))
            }
        }
    }

    fn text_term(
        &mut self,
        text: &str,
        quoted: bool,
        case: bool,
        word: bool,
    ) -> Result<Node, QueryError> {
        if text.is_empty() {
            return Ok(Node::All);
        }
        if text.contains('\\') {
            return Ok(self.path_term(text));
        }
        let folded = |s: &str| if case { s.to_string() } else { fold_str(s) };
        let is_glob =
            self.mode == Mode::Glob || (!quoted && (text.contains('*') || text.contains('?')));
        if is_glob {
            return Ok(Node::Term(Term::Glob {
                glob: Glob::compile(&folded(text))?,
                case_sensitive: case,
            }));
        }
        let needle = folded(text).into_bytes();
        Ok(Node::Term(if word || self.mode == Mode::WholeWord {
            Term::WholeWord {
                needle,
                case_sensitive: case,
            }
        } else {
            Term::Substring {
                needle,
                case_sensitive: case,
            }
        }))
    }

    fn path_term(&mut self, text: &str) -> Node {
        let id = self.path_terms;
        self.path_terms += 1;
        Node::Term(Term::Path {
            needle: fold_str(text).into_bytes(),
            id,
        })
    }

    fn word(
        &mut self,
        modifier: Option<&str>,
        text: &str,
        quoted: bool,
    ) -> Result<Node, QueryError> {
        let case = self.case_sensitive;
        match modifier {
            None => self.text_term(text, quoted, case, false),
            Some("case") => self.text_term(text, quoted, true, false),
            Some("ww") => self.text_term(text, quoted, case, true),
            Some("regex") => {
                let pat = if case {
                    text.to_string()
                } else {
                    format!("(?i){text}")
                };
                Ok(Node::Term(regex_term(text, &pat)?))
            }
            Some("path") => Ok(if text.is_empty() {
                Node::All
            } else {
                self.path_term(text)
            }),
            Some("ext") => {
                let exts: Vec<Vec<u8>> = text
                    .split([';', ','])
                    .map(|e| fold_str(e.trim_start_matches('.')).into_bytes())
                    .filter(|e| !e.is_empty())
                    .collect();
                Ok(if exts.is_empty() {
                    Node::All
                } else {
                    Node::Term(Term::Ext(exts))
                })
            }
            Some("drive") => {
                let drives: Vec<char> = text
                    .split([';', ','])
                    .filter_map(|d| d.chars().next())
                    .filter(char::is_ascii_alphabetic)
                    .map(|c| c.to_ascii_uppercase())
                    .collect();
                Ok(Node::Term(Term::Drive(drives)))
            }
            Some(m @ ("folder" | "file")) => {
                let kind = Node::Term(Term::IsDir(m == "folder"));
                if text.is_empty() {
                    Ok(kind)
                } else {
                    Ok(Node::And(vec![
                        kind,
                        self.text_term(text, quoted, case, false)?,
                    ]))
                }
            }
            Some(other) => Err(QueryError::Syntax(format!("unknown modifier {other}:"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Node {
        Query::parse(s, Mode::Substring, false).unwrap().root
    }

    #[test]
    fn deep_nesting_and_long_queries_are_refused_not_crashed() {
        let parse = |s: &str| Query::parse(s, Mode::Substring, false);
        // Within the limits.
        assert!(parse(&format!("{}a", "!".repeat(40))).is_ok());
        assert!(parse(&format!("{}a{}", "( ".repeat(40), " )".repeat(40))).is_ok());
        // Beyond them: an error, never a stack overflow.
        assert!(parse(&format!("{}a", "!".repeat(5000))).is_err());
        assert!(parse(&format!("{}a", "( ".repeat(3000))).is_err());
        assert!(parse(&"a ".repeat(10_000)).is_err());
    }

    /// Compact rendering of the AST for assertions.
    fn show(n: &Node) -> String {
        match n {
            Node::All => "*".into(),
            Node::Not(x) => format!("!{}", show(x)),
            Node::And(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(" & ")),
            Node::Or(v) => format!("({})", v.iter().map(show).collect::<Vec<_>>().join(" | ")),
            Node::Term(t) => match t {
                Term::Substring {
                    needle,
                    case_sensitive,
                } => {
                    format!(
                        "{}{}",
                        if *case_sensitive { "case:" } else { "" },
                        String::from_utf8_lossy(needle)
                    )
                }
                Term::WholeWord { needle, .. } => format!("ww:{}", String::from_utf8_lossy(needle)),
                Term::Glob { .. } => "glob".into(),
                Term::Regex { re, .. } => format!("re:{}", re.as_str()),
                Term::Path { needle, id } => {
                    format!("path{id}:{}", String::from_utf8_lossy(needle))
                }
                Term::Ext(e) => format!(
                    "ext:{}",
                    e.iter()
                        .map(|x| String::from_utf8_lossy(x).into_owned())
                        .collect::<Vec<_>>()
                        .join(";")
                ),
                Term::IsDir(d) => if *d { "DIR" } else { "FILE" }.into(),
                Term::Drive(d) => format!("drive:{}", d.iter().collect::<String>()),
            },
        }
    }

    #[test]
    fn precedence_or_binds_tighter_than_and() {
        assert_eq!(show(&p("a b|c")), "(a & (b | c))");
        assert_eq!(show(&p("a|b c|d")), "((a | b) & (c | d))");
    }

    #[test]
    fn not_parens_and_quotes() {
        assert_eq!(show(&p("!tmp report")), "(!tmp & report)");
        assert_eq!(show(&p("(a | b) !(c d)")), "((a | b) & !(c & d))");
        assert_eq!(show(&p("\"Program Files\" x")), "(program files & x)");
    }

    #[test]
    fn modifiers() {
        assert_eq!(show(&p("ext:RS;.toml")), "ext:rs;toml");
        assert_eq!(show(&p("folder:")), "DIR");
        assert_eq!(show(&p("file:report")), "(FILE & report)");
        assert_eq!(
            show(&p("path:\"Program Files\" foo")),
            "(path0:program files & foo)"
        );
        assert_eq!(show(&p("drive:c;D x")), "(drive:CD & x)");
        assert_eq!(show(&p("case:README")), "case:README");
        assert_eq!(show(&p("ww:main")), "ww:main");
        assert_eq!(show(&p("regex:^a.*b$")), "re:(?i)^a.*b$");
    }

    #[test]
    fn backslash_means_path_and_unknown_modifier_is_literal() {
        assert_eq!(
            show(&p("users\\alex x\\y")),
            "(path0:users\\alex & path1:x\\y)"
        );
        assert_eq!(show(&p("foo:bar")), "foo:bar");
        assert_eq!(show(&p("c:\\windows")), "path0:c:\\windows");
    }

    #[test]
    fn wildcards_make_globs_unless_quoted() {
        assert_eq!(show(&p("*.rs")), "glob");
        assert_eq!(show(&p("\"a*b\"")), "a*b");
    }

    #[test]
    fn empty_and_degenerate_queries() {
        assert_eq!(show(&p("")), "*");
        assert_eq!(show(&p("   ")), "*");
        assert_eq!(show(&p("a |")), "a");
        assert_eq!(show(&p("| a")), "a");
        assert_eq!(show(&p("a !")), "(a & *)");
        assert!(Query::parse("(a", Mode::Substring, false).is_err());
        assert!(Query::parse("a)", Mode::Substring, false).is_err());
        assert!(Query::parse("\"open", Mode::Substring, false).is_err());
        assert!(Query::parse("regex:\"(\"", Mode::Substring, false).is_err());
    }

    #[test]
    fn whole_query_modes() {
        let q = Query::parse("a b|c", Mode::Regex, false).unwrap();
        assert_eq!(show(&q.root), "re:(?i)a b|c");
        let q = Query::parse("abc def", Mode::Fuzzy, false).unwrap();
        assert_eq!(q.fuzzy.as_deref(), Some("abc def"));
        let q = Query::parse("abc", Mode::Glob, false).unwrap();
        assert_eq!(show(&q.root), "glob");
    }

    #[test]
    fn regex_literal_extraction() {
        let s = |v: Option<Vec<Vec<u8>>>| {
            v.map(|v| {
                v.into_iter()
                    .map(|l| String::from_utf8(l).unwrap())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            s(regex_literals(r"^Config.*\.json$")),
            Some(vec!["config".into()])
        );
        assert_eq!(
            s(regex_literals(r"(foo|bar)\d+")),
            Some(vec!["bar".into(), "foo".into()])
        );
        assert_eq!(s(regex_literals(r"\d{4}")), None);
        assert_eq!(s(regex_literals(r".*")), None);
        assert_eq!(s(regex_literals(r"(?i)abc")), Some(vec!["abc".into()]));
    }

    #[test]
    fn glob_matching() {
        let g = |p: &str, s: &str| Glob::compile(p).unwrap().is_match(s.as_bytes());
        assert!(g("*.rs", "main.rs"));
        assert!(!g("*.rs", "main.rsx"));
        assert!(g("main*", "main.rs"));
        assert!(g("a*b*c", "aXXbYYc"));
        assert!(!g("a*b*c", "aXXcYYb"));
        assert!(g("abc", "abc"));
        assert!(!g("abc", "abcd"));
        assert!(g("*", ""));
        assert!(g("a*a", "aa"));
        assert!(!g("ab*ba", "aba"));
        assert!(g("?.rs", "a.rs"));
        assert!(!g("?.rs", "ab.rs"));
        assert!(g("文?.txt", "文件.txt"));
    }
}
