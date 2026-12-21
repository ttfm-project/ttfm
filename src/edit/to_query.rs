use super::search_and_apply_captures::Captured;

enum Part {
    Text(String),
    Capture { number: String, quoted: bool },
}

pub(super) struct ToQuery(Vec<Part>);

fn escape_value(value: &str, quoted: bool) -> String {
    let needs = |c: char| match quoted {
        true => matches!(c, '\\' | '"' | '\'' | '*' | '?' | '[' | ']'),
        false => {
            !(c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':'))
        }
    };
    value
        .chars()
        .flat_map(|c| needs(c).then_some('\\').into_iter().chain([c]))
        .collect()
}

fn capture_end(rest: &str, quote: Option<char>) -> Option<usize> {
    rest.find('}')
        .filter(|end| quote.is_none_or(|q| !rest[..*end].contains(q)))
}

fn push_text(parts: &mut [Part], text: &str) {
    if let Some(Part::Text(last)) = parts.last_mut() {
        last.push_str(text);
    }
}

impl ToQuery {
    pub(super) fn parse(query: &str) -> Self {
        let mut parts = vec![Part::Text(String::new())];
        let mut quote: Option<char> = None;
        let mut rest = query;
        while let Some(c) = rest.chars().next() {
            let taken = match c {
                '\\' => {
                    c.len_utf8()
                        + rest[1..].chars().next().map_or(0, char::len_utf8)
                }
                '{' if capture_end(rest, quote).is_some() => {
                    let end = capture_end(rest, quote).unwrap();
                    parts.push(Part::Capture {
                        number: rest[1..end].to_string(),
                        quoted: quote.is_some(),
                    });
                    parts.push(Part::Text(String::new()));
                    rest = &rest[end + 1..];
                    continue;
                }
                _ => c.len_utf8(),
            };
            match (quote, c) {
                (None, '"' | '\'') => quote = Some(c),
                (Some(q), _) if q == c => quote = None,
                _ => {}
            }
            push_text(&mut parts, &rest[..taken]);
            rest = &rest[taken..];
        }
        Self(parts)
    }

    pub(super) fn braced(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter_map(|p| match p {
            Part::Capture { number, .. } => Some(number.as_str()),
            Part::Text(_) => None,
        })
    }

    pub(super) fn expand(&self, captured: &Captured) -> Option<String> {
        self.0
            .iter()
            .map(|p| match p {
                Part::Text(s) => Some(s.clone()),
                Part::Capture { number, quoted } => Some(escape_value(
                    captured.get(&number.parse().ok()?)?,
                    *quoted,
                )),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_values_are_escaped_for_their_place() {
        let expand = |q: &str, v: &str| {
            ToQuery::parse(q)
                .expand(&Captured::from([(1, v.to_string())]))
                .unwrap()
        };
        assert_eq!(expand("path:/x/{1}.md", "a b*"), "path:/x/a\\ b\\*.md");
        assert_eq!(
            expand("tag:\"status:{1}\"", "a \"b\""),
            "tag:\"status:a \\\"b\\\"\""
        );
        assert_eq!(
            expand("memo:\"\\{1}\" & x:{1}", "v"),
            "memo:\"\\{1}\" & x:v"
        );
        assert_eq!(
            expand("name:\"a{b\" & x:\"c}{1}\"", "v"),
            "name:\"a{b\" & x:\"c}v\""
        );
        assert_eq!(
            ToQuery::parse("a:{2} | b:{1}").braced().collect::<Vec<_>>(),
            ["2", "1"]
        );
    }
}
