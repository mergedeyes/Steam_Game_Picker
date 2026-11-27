//! Parser for Valve's text KeyValues format (`.vdf`).

#[derive(Debug, PartialEq)]
pub enum Node {
    Str(String),
    Map(Vec<(String, Node)>),
}

impl Node {
    /// Look up a child. Steam's casing of keys varies between installs ("Valve" vs "valve").
    pub fn get(&self, key: &str) -> Option<&Node> {
        self.entries()
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    pub fn get_path(&self, path: &[&str]) -> Option<&Node> {
        path.iter().try_fold(self, |node, key| node.get(key))
    }

    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(Node::Str(s)) => Some(s),
            _ => None,
        }
    }

    pub fn entries(&self) -> &[(String, Node)] {
        match self {
            Node::Map(entries) => entries,
            Node::Str(_) => &[],
        }
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Text(String),
    Open,
    Close,
}

fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => tokens.push(Token::Open),
            '}' => tokens.push(Token::Close),
            '"' => {
                let mut text = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => text.push('\n'),
                            Some('t') => text.push('\t'),
                            Some(other) => text.push(other),
                            None => break,
                        },
                        other => text.push(other),
                    }
                }
                tokens.push(Token::Text(text));
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            first => {
                let mut text = String::from(first);
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() || matches!(c, '{' | '}' | '"') {
                        break;
                    }
                    text.push(c);
                    chars.next();
                }
                // `[$WIN32]` style conditionals follow a value and aren't data.
                if !(text.starts_with('[') && text.ends_with(']')) {
                    tokens.push(Token::Text(text));
                }
            }
        }
    }
    tokens
}

/// Parse a document. Unterminated input yields what was read so far.
pub fn parse(input: &str) -> Node {
    let tokens = tokenize(input);
    let mut iter = tokens.into_iter().peekable();
    Node::Map(parse_entries(&mut iter))
}

fn parse_entries<I: Iterator<Item = Token>>(tokens: &mut std::iter::Peekable<I>) -> Vec<(String, Node)> {
    let mut entries = Vec::new();
    while let Some(token) = tokens.next() {
        let key = match token {
            Token::Text(key) => key,
            Token::Close => break,
            Token::Open => continue,
        };
        match tokens.next() {
            Some(Token::Text(value)) => entries.push((key, Node::Str(value))),
            Some(Token::Open) => entries.push((key, Node::Map(parse_entries(tokens)))),
            Some(Token::Close) | None => break,
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_maps_across_lines_and_on_one_line() {
        let doc = parse("\"a\"\n{\n\t\"b\"\t\t\"1\"\n\t\"c\" { \"d\" \"2\" }\n}\n\"e\" \"3\"");
        assert_eq!(doc.get_path(&["a", "b"]), Some(&Node::Str("1".into())));
        assert_eq!(doc.get_path(&["a", "c", "d"]), Some(&Node::Str("2".into())));
        assert_eq!(doc.str("e"), Some("3"));
    }

    #[test]
    fn keys_match_case_insensitively() {
        let doc = parse("\"Software\" { \"valve\" { \"x\" \"1\" } }");
        assert!(doc.get_path(&["software", "Valve", "X"]).is_some());
    }

    #[test]
    fn handles_escapes_comments_and_conditionals() {
        let doc = parse("// note\n\"p\" \"C:\\\\x \\\"y\\\"\" [$WIN32]\nbare value");
        assert_eq!(doc.str("p"), Some("C:\\x \"y\""));
        assert_eq!(doc.str("bare"), Some("value"));
    }

    #[test]
    fn unterminated_input_does_not_panic() {
        let doc = parse("\"a\" { \"b\" \"1\"");
        assert_eq!(doc.get_path(&["a", "b"]), Some(&Node::Str("1".into())));
        parse("\"a\" \"unclosed");
        parse("}}}{{{");
    }
}
