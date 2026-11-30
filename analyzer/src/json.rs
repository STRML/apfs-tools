use std::fmt::Write;

pub fn quote(value: &str) -> String {
    let mut result = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\0'..='\u{1f}' => write!(result, "\\u{:04x}", ch as u32).unwrap(),
            _ => result.push(ch),
        }
    }
    result.push('"');
    result
}
pub fn object<const N: usize>(fields: [(&str, String); N]) -> String {
    let fields = fields.map(|(name, value)| format!("{}:{value}", quote(name)));
    format!("{{{}}}", fields.join(","))
}
pub fn array(values: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", values.into_iter().collect::<Vec<_>>().join(","))
}

pub fn nullable<T>(value: Option<&T>, format: impl FnOnce(&T) -> String) -> String {
    value.map_or_else(|| "null".into(), format)
}

pub fn pretty(json: &str) -> String {
    let mut formatted = String::new();
    let mut depth = 0usize;
    let mut chars = json.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => copy_string(&mut chars, &mut formatted),
            '{' | '[' => {
                let close = if ch == '{' { '}' } else { ']' };
                formatted.push(ch);
                if chars.peek() == Some(&close) {
                    formatted.push(chars.next().unwrap());
                } else {
                    depth += 1;
                    newline(&mut formatted, depth);
                }
            }
            '}' | ']' => {
                depth -= 1;
                newline(&mut formatted, depth);
                formatted.push(ch);
            }
            ',' => {
                formatted.push(ch);
                newline(&mut formatted, depth);
            }
            ':' => formatted.push_str(": "),
            _ => formatted.push(ch),
        }
    }
    formatted
}

fn copy_string(chars: &mut impl Iterator<Item = char>, to: &mut String) {
    to.push('"');
    while let Some(ch) = chars.next() {
        to.push(ch);
        if ch == '"' {
            break;
        }
        if ch == '\\' {
            to.push(chars.next().unwrap());
        }
    }
}

fn newline(to: &mut String, depth: usize) {
    to.push('\n');
    to.extend(std::iter::repeat_n(' ', 2 * depth));
}
