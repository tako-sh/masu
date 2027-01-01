use std::collections::BTreeMap;

use crate::{BuildError, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heredoc {
    pub raw_token: String,
    pub marker: String,
    pub content: String,
    pub expand: bool,
    pub strip_tabs: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub line: usize,
    pub dependency_step: bool,
    pub keyword: String,
    pub args: String,
    pub heredocs: Vec<Heredoc>,
}

// Stage dependencies must be known before the first pull. Parse their literal
// values here and leave expansion of unrelated options to the stage executor.
fn set_source(source: &mut Option<String>, value: &str, flag: &str) -> Result<()> {
    if source.is_some() {
        return Err(BuildError::new(format!("duplicate {flag}")));
    }
    if value.contains('$') {
        return Err(BuildError::unsupported(format!(
            "{flag} requires a literal source, variable expansion is not supported"
        )));
    }
    let value = expand_value(value, &BTreeMap::new())?;
    if value.is_empty() {
        return Err(BuildError::new(format!("{flag} requires a source")));
    }
    *source = Some(value);
    Ok(())
}

#[derive(Default)]
pub struct CopyPrefix<'a> {
    pub from: Option<String>,
    pub flags: Vec<&'a str>,
    pub body: &'a str,
}

pub fn find_unquoted_space(input: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                }
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
            }
            b if quote.is_none() && b.is_ascii_whitespace() => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

pub fn copy_prefix(args: &str, allow_from: bool) -> Result<CopyPrefix<'_>> {
    let mut prefix = CopyPrefix {
        body: args.trim_start(),
        ..Default::default()
    };
    while let Some(rest) = prefix.body.strip_prefix("--") {
        let end = find_unquoted_space(rest).unwrap_or(rest.len());
        let token = &rest[..end];
        if token == "from" || token.starts_with("from=") {
            if !allow_from {
                return Err(BuildError::new("ADD does not support --from"));
            }
            set_source(
                &mut prefix.from,
                token.strip_prefix("from=").unwrap_or(""),
                "COPY --from",
            )?;
        } else {
            prefix.flags.push(token);
        }
        prefix.body = rest[end..].trim_start();
    }
    Ok(prefix)
}

pub fn next_run_flag<'a>(rest: &mut &'a str) -> Result<Option<(&'a str, &'a str)>> {
    if !rest.starts_with("--") {
        return Ok(None);
    }
    let end = find_unquoted_space(rest).unwrap_or(rest.len());
    let token = &rest[..end];
    if token == "--" {
        return Ok(None);
    }
    *rest = rest[end..].trim_start();
    if let Some((name, value)) = token.split_once('=') {
        return Ok(Some((name, value)));
    }
    if !matches!(token, "--mount" | "--security" | "--network") {
        return Ok(Some((token, "")));
    }
    if rest.is_empty() {
        return Err(BuildError::new(format!("RUN {token} requires a value")));
    }
    let end = find_unquoted_space(rest).unwrap_or(rest.len());
    let value = &rest[..end];
    *rest = rest[end..].trim_start();
    Ok(Some((token, value)))
}

#[derive(Default)]
pub struct MountOptions<'a> {
    pub from: Option<String>,
    pub fields: Vec<(&'a str, &'a str)>,
}

pub fn mount_options(raw: &str) -> Result<MountOptions<'_>> {
    let mut options = MountOptions::default();
    let raw = raw
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(raw);
    // Split before expanding field values so an ARG cannot introduce a
    // dependency that was absent when planning the build.
    for part in raw.split(',') {
        let (key, value) = part.split_once('=').unwrap_or((part, "true"));
        if key.trim() == "from" {
            if !part.contains('=') {
                return Err(BuildError::new("RUN --mount from requires a source"));
            }
            set_source(&mut options.from, value.trim(), "RUN --mount from")?;
        } else {
            options.fields.push((key.trim(), value.trim()));
        }
    }
    Ok(options)
}

fn scan_heredoc_markers(line: &str) -> Vec<(String, String, bool, bool)> {
    let bytes = line.as_bytes();
    let mut markers = Vec::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && q != b'\'' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => {
                quote = Some(b);
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'<' => {
                if i + 2 < bytes.len() && bytes[i + 2] == b'<' {
                    i += 3;
                    continue;
                }
                if i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || matches!(bytes[i - 1], b'_' | b')' | b']'))
                {
                    i += 2;
                    continue;
                }
                let start = i;
                i += 2;
                let mut strip_tabs = false;
                if i < bytes.len() && bytes[i] == b'-' {
                    strip_tabs = true;
                    i += 1;
                }
                let delimiter_quote = if i < bytes.len() && matches!(bytes[i], b'\'' | b'"') {
                    let q = bytes[i];
                    i += 1;
                    Some(q)
                } else {
                    None
                };
                let marker_start = i;
                // COPY uses the delimiter as a filename. Keep it a single
                // component, including for dotted filenames.
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b'.'))
                {
                    i += 1;
                }
                let marker = &line[marker_start..i];
                if matches!(marker, "" | "." | "..") {
                    i = start + 2;
                    continue;
                }
                if let Some(q) = delimiter_quote {
                    if i < bytes.len() && bytes[i] == q {
                        i += 1;
                    } else {
                        i = start + 2;
                        continue;
                    }
                }
                if i < bytes.len()
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'|' | b'&' | b';' | b')'
                    )
                {
                    continue;
                }
                let raw_token = line[start..i].to_string();
                markers.push((
                    raw_token,
                    marker.to_string(),
                    delimiter_quote.is_none(),
                    strip_tabs,
                ));
            }
            _ => i += 1,
        }
    }
    markers
}

pub fn parse(text: &str) -> Result<Vec<Instruction>> {
    let mut escape = '\\';
    let mut directives = true;
    let mut saw_escape = false;
    let mut instructions = Vec::new();
    let mut pending = String::new();
    let mut pending_line = 0usize;
    let mut dependency_step = false;
    let lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    let mut index = 0usize;

    while index < lines.len() {
        let raw = lines[index];
        index += 1;
        let line_no = index;
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let trimmed = line.trim();
        if directives {
            // Docker stops recognizing parser directives at the first
            // ordinary comment, empty line, or instruction.
            if let Some((name, value)) = trimmed.strip_prefix('#').and_then(|s| s.split_once('=')) {
                let name = name.trim().to_ascii_lowercase();
                if name == "escape" {
                    if saw_escape {
                        return Err(BuildError::new(format!(
                            "Dockerfile line {line_no}: duplicate escape directive"
                        )));
                    }
                    saw_escape = true;
                    escape = match value.trim() {
                        "\\" => '\\',
                        "`" => '`',
                        _ => {
                            return Err(BuildError::new(format!(
                                "Dockerfile line {line_no}: invalid escape directive"
                            )));
                        }
                    };
                    continue;
                }
                if matches!(name.as_str(), "syntax" | "check") {
                    continue;
                }
            }
            directives = false;
        }
        if pending.is_empty() && trimmed == "# roka:dependencies" {
            dependency_step = true;
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if pending.is_empty() {
            pending_line = line_no;
        }
        // Remove only the continuation escape and trailing horizontal space.
        // The original whitespace on either side belongs to the argument.
        let content = line.trim_end_matches([' ', '\t']);
        let escapes = content.len() - content.trim_end_matches(escape).len();
        if escapes % 2 == 1 {
            pending.push_str(&content[..content.len() - 1]);
            continue;
        }
        pending.push_str(line);
        let logical = std::mem::take(&mut pending);
        let trimmed = logical.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let keyword = parts.next().unwrap_or_default().to_ascii_lowercase();
        let args = parts.next().unwrap_or_default().trim().to_string();
        if args.is_empty() {
            return Err(BuildError::new(format!(
                "Dockerfile line {pending_line}: missing arguments for {}",
                keyword.to_ascii_uppercase()
            )));
        }
        let command = if keyword == "onbuild" {
            args.split_whitespace().next().unwrap_or_default()
        } else {
            &keyword
        };
        let mut heredocs = Vec::new();
        if ["run", "copy", "add"]
            .iter()
            .any(|name| command.eq_ignore_ascii_case(name))
        {
            let markers = scan_heredoc_markers(&args);
            for (raw_token, marker, expand, strip_tabs) in markers {
                let mut content = String::new();
                let mut terminated = false;
                while index < lines.len() {
                    let raw_line = lines[index];
                    index += 1;
                    let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                    let stripped = if strip_tabs {
                        text.trim_start_matches('\t')
                    } else {
                        text
                    };
                    if stripped == marker {
                        terminated = true;
                        break;
                    }
                    content.push_str(stripped);
                    content.push('\n');
                }
                if !terminated {
                    return Err(BuildError::new(format!(
                        "Dockerfile line {pending_line}: unterminated heredoc '{marker}'"
                    )));
                }
                heredocs.push(Heredoc {
                    raw_token,
                    marker,
                    content,
                    expand,
                    strip_tabs,
                });
            }
        }
        instructions.push(Instruction {
            line: pending_line,
            dependency_step: std::mem::take(&mut dependency_step),
            keyword,
            args,
            heredocs,
        });
    }
    if !pending.trim().is_empty() {
        return Err(BuildError::new(format!(
            "Dockerfile line {pending_line}: unfinished line continuation"
        )));
    }
    Ok(instructions)
}
/// Lex one Dockerfile word list with quote handling and environment replacement.
pub fn expand_words(input: &str, vars: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut active = false;
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if quote.is_none() && (b == b' ' || b == b'\t' || b == b'\n' || b == b'\r') {
            if active {
                words.push(std::mem::take(&mut current));
                active = false;
            }
            i += 1;
            continue;
        }
        active = true;
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                } else {
                    current.push(b as char);
                }
                i += 1;
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
                if i >= bytes.len() {
                    return Err(BuildError::new("trailing escape in Dockerfile argument"));
                }
                if quote == Some(b'"') && !matches!(bytes[i], b'$' | b'"' | b'\\') {
                    current.push('\\');
                }
                push_utf8_char(&mut current, bytes, &mut i);
            }
            b'$' if quote != Some(b'\'') => {
                i += 1;
                expand_dollar(input, bytes, &mut i, vars, &mut current)?;
            }
            _ => push_utf8_char(&mut current, bytes, &mut i),
        }
    }
    if quote.is_some() {
        return Err(BuildError::new("unclosed quote in Dockerfile argument"));
    }
    if active {
        words.push(current);
    }
    Ok(words)
}

/// Expand and unquote a string, treating it as one value.
pub fn expand_value(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    expand_scalar(input, vars, false)
}

fn expand_scalar(input: &str, vars: &BTreeMap<String, String>, pattern: bool) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(b);
                } else {
                    out.push(b as char);
                }
                i += 1;
            }
            b'\\' if quote != Some(b'\'') => {
                i += 1;
                if i >= bytes.len() {
                    return Err(BuildError::new("trailing escape in Dockerfile value"));
                }
                if (pattern && matches!(bytes[i], b'*' | b'?' | b'\\'))
                    || (quote == Some(b'"') && !matches!(bytes[i], b'$' | b'"' | b'\\'))
                {
                    out.push('\\');
                }
                push_utf8_char(&mut out, bytes, &mut i);
            }
            b'$' if quote != Some(b'\'') => {
                i += 1;
                expand_dollar(input, bytes, &mut i, vars, &mut out)?;
            }
            _ => push_utf8_char(&mut out, bytes, &mut i),
        }
    }
    if quote.is_some() {
        return Err(BuildError::new("unclosed quote in Dockerfile value"));
    }
    Ok(out)
}

/// Expand Dockerfile variables in heredoc content without stripping quotes or
/// backslashes that belong to the script or file body.
pub fn expand_heredoc(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push('$');
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            i += 1;
            expand_dollar(input, bytes, &mut i, vars, &mut out)?;
            continue;
        }
        push_utf8_char(&mut out, bytes, &mut i);
    }
    Ok(out)
}

fn push_utf8_char(out: &mut String, bytes: &[u8], i: &mut usize) {
    let start = *i;
    let first = bytes[start];
    let width = if first < 0x80 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else {
        4
    };
    let end = (start + width).min(bytes.len());
    if let Ok(s) = std::str::from_utf8(&bytes[start..end]) {
        out.push_str(s);
    } else {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    *i = end;
}

fn expand_dollar(
    source: &str,
    bytes: &[u8],
    i: &mut usize,
    vars: &BTreeMap<String, String>,
    out: &mut String,
) -> Result<()> {
    if *i >= bytes.len() {
        out.push('$');
        return Ok(());
    }
    let b = bytes[*i];
    if b == b'{' {
        *i += 1;
        let start = *i;
        *i += modifier_delimiter(&source[start..], '}')?
            .ok_or_else(|| BuildError::new("unterminated variable expansion in Dockerfile"))?;
        let body = &source[start..*i];
        *i += 1;
        expand_braced(body, vars, out)?;
        return Ok(());
    }
    if b == b'_' || b.is_ascii_alphabetic() {
        let start = *i;
        while *i < bytes.len() && (bytes[*i] == b'_' || bytes[*i].is_ascii_alphanumeric()) {
            *i += 1;
        }
        let name = &source[start..*i];
        if let Some(value) = vars.get(name) {
            out.push_str(value);
        }
        return Ok(());
    }
    if b == b'$' {
        out.push('$');
        *i += 1;
        return Ok(());
    }
    out.push('$');
    Ok(())
}

// The slash in a nested expression like ${FILE/${PATH#*/}/new} belongs
// to the inner pattern. Escaped delimiters are literal too.
fn modifier_delimiter(input: &str, delimiter: char) -> Result<Option<usize>> {
    let mut depth = 0;
    let mut chars = input.char_indices();
    let mut quote = None;
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '\\' if quote != Some('\'') => {
                chars.next();
            }
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            _ if quote == Some(ch) => quote = None,
            _ if quote.is_some() => {}
            '{' => {
                depth += 1;
                if depth > 64 {
                    return Err(BuildError::new("Dockerfile variable nesting too deep"));
                }
            }
            '}' if depth > 0 => depth -= 1,
            _ if ch == delimiter && depth == 0 => return Ok(Some(offset)),
            _ => {}
        }
    }
    Ok(None)
}

// Dockerfile patterns recognize '*' and '?'. Quote every other character
// before compiling, including regex metacharacters like '.' and '['.
fn pattern_regex(raw: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let expanded = expand_scalar(raw, vars, true)?;
    let mut pattern = String::new();
    let mut chars = expanded.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            _ => {
                let literal = if ch == '\\' {
                    chars.next().unwrap_or(ch)
                } else {
                    ch
                };
                if r"\.+*?()|[]{}^$".contains(literal) {
                    pattern.push('\\');
                }
                pattern.push(literal);
            }
        }
    }
    Ok(pattern)
}

fn expand_pattern_modifier(
    value: &str,
    modifier: &str,
    vars: &BTreeMap<String, String>,
    out: &mut String,
) -> Result<()> {
    let operator = &modifier[..1];
    let rest = &modifier[1..];
    let repeated = rest.starts_with(operator);
    let word = rest.strip_prefix(operator).unwrap_or(rest);
    let compile = |pattern: &str| {
        regex::RegexBuilder::new(pattern)
            .dot_matches_new_line(true)
            .size_limit(1 << 20)
            .build()
            .map_err(|_| BuildError::new("invalid or oversized Dockerfile pattern"))
    };
    if operator == "/" {
        let slash = modifier_delimiter(word, '/')?
            .ok_or_else(|| BuildError::new("missing '/' in Dockerfile variable substitution"))?;
        let pattern = compile(&pattern_regex(&word[..slash], vars)?)?;
        let replacement = expand_value(&word[slash + 1..], vars)?;
        let limit = if repeated { 0 } else { 1 };
        out.push_str(&pattern.replacen(value, limit, regex::NoExpand(&replacement)));
    } else {
        let pattern = pattern_regex(word, vars)?;
        // Anchor at the requested end. Greediness determines which part
        // gets a longer match: the discarded pattern or the kept text.
        let expression = match (operator, repeated) {
            ("#", false) => format!(r"\A(?U:{pattern})(.*)\z"),
            ("#", true) => format!(r"\A{pattern}(.*)\z"),
            ("%", false) => format!(r"\A(.*){pattern}\z"),
            ("%", true) => format!(r"\A(.*?){pattern}\z"),
            _ => unreachable!(),
        };
        if let Some(parts) = compile(&expression)?.captures(value) {
            out.push_str(&parts[1]);
        } else {
            out.push_str(value);
        }
    }
    Ok(())
}

fn expand_braced(body: &str, vars: &BTreeMap<String, String>, out: &mut String) -> Result<()> {
    let bytes = body.as_bytes();
    let mut name_end = 0usize;
    while name_end < bytes.len()
        && (bytes[name_end] == b'_' || bytes[name_end].is_ascii_alphanumeric())
    {
        name_end += 1;
    }
    let name = &body[..name_end];
    if name.is_empty() {
        return Err(BuildError::new(format!(
            "invalid variable expansion ${{{body}}}"
        )));
    }
    let value = vars.get(name).map(String::as_str);
    if name_end == body.len() {
        if let Some(value) = value {
            out.push_str(value);
        }
        return Ok(());
    }
    let rest = &body[name_end..];
    if rest.starts_with(['#', '%', '/']) {
        return expand_pattern_modifier(value.unwrap_or_default(), rest, vars, out);
    }
    let (op, word) = if let Some(w) = rest.strip_prefix(":-") {
        (":-", w)
    } else if let Some(w) = rest.strip_prefix(":?") {
        (":?", w)
    } else if let Some(w) = rest.strip_prefix(":+") {
        (":+", w)
    } else if let Some(w) = rest.strip_prefix('-') {
        ("-", w)
    } else if let Some(w) = rest.strip_prefix('?') {
        ("?", w)
    } else if let Some(w) = rest.strip_prefix('+') {
        ("+", w)
    } else {
        return Err(BuildError::unsupported(format!(
            "unsupported variable expansion ${{{body}}}"
        )));
    };
    let set = value.is_some_and(|v| !v.is_empty());
    let defined = value.is_some();
    match op {
        ":-" | "-" => {
            if if op == ":-" { !set } else { !defined } {
                let expanded = expand_value(word, vars)?;
                out.push_str(&expanded);
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":?" | "?" => {
            if if op == ":?" { !set } else { !defined } {
                let expanded = expand_value(word, vars)?;
                return Err(BuildError::new(format!(
                    "{name}: {}",
                    if expanded.is_empty() {
                        "variable is not set"
                    } else {
                        &expanded
                    }
                )));
            } else if let Some(value) = value {
                out.push_str(value);
            }
        }
        ":+" | "+" => {
            if if op == ":+" { set } else { defined } {
                let expanded = expand_value(word, vars)?;
                out.push_str(&expanded);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub fn parse_json_strings(input: &str, line: usize) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| BuildError::new(format!("Dockerfile line {line}: invalid JSON array: {e}")))?;
    let array = value
        .as_array()
        .ok_or_else(|| BuildError::new(format!("Dockerfile line {line}: expected a JSON array")))?;
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let s = item.as_str().ok_or_else(|| {
            BuildError::new(format!(
                "Dockerfile line {line}: JSON array must contain strings"
            ))
        })?;
        out.push(s.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_continuations_comments_and_directives() {
        let text = concat!(
            "# syntax=docker/dockerfile:1\n",
            "# escape=`\n",
            "FROM alpine:3.22\n",
            "RUN echo one `\n",
            "  && echo two\n",
            "# comment\n",
            "COPY . /app\n"
        );
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].keyword, "from");
        assert_eq!(parsed[0].args, "alpine:3.22");
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "echo one   && echo two");
        assert_eq!(parsed[2].keyword, "copy");
    }
    #[test]
    fn joins_physical_lines_without_changing_argument_text() {
        let instructions = parse(concat!(
            "\u{feff}# EsCaPe = `\r\n",
            "FROM al`  \r\n",
            "pine\r\n",
            "ENV KEY=\"one `\n",
            "  # ignored\n",
            "\n",
            "  two\"\n",
            "COPY --from=bu`\n",
            "ilder /bin /bin\n",
        ))
        .unwrap();
        assert_eq!(instructions[0].args, "alpine");
        assert_eq!(instructions[1].line, 4);
        assert_eq!(instructions[1].args, "KEY=\"one   two\"");
        assert_eq!(
            copy_prefix(&instructions[2].args, true)
                .unwrap()
                .from
                .as_deref(),
            Some("builder")
        );
        assert!(parse("# escape=`\n# escape=\\\nFROM scratch").is_err());
        // A parser directive following an ordinary comment is a comment too.
        assert_eq!(
            parse("# title\n# escape=`\nFROM scr\\\natch").unwrap()[0].args,
            "scratch"
        );
    }

    #[test]
    fn quoted_mount_targets_preserve_literal_stage_dependencies() {
        let mut args = r#"--mount=from=build,target="/opt/my files" echo done"#;
        let (_, flags) = next_run_flag(&mut args).unwrap().unwrap();
        let options = mount_options(flags).unwrap();
        assert_eq!(options.from.as_deref(), Some("build"));
        assert_eq!(options.fields, [("target", r#""/opt/my files""#)]);
        assert_eq!(args, "echo done");
        assert!(mount_options("from=${NAME##*/}").is_err_and(|err| err.is_unsupported()));
    }

    #[test]
    fn expands_dockerfile_pattern_modifiers() {
        let vars = BTreeMap::from([
            ("PATH".to_owned(), "org/bin/tool.tar.gz".to_owned()),
            ("DOT".to_owned(), ".".to_owned()),
            ("GLOB".to_owned(), "one*two?three".to_owned()),
            ("UNICODE".to_owned(), "café".to_owned()),
        ]);
        for (expression, expected) in [
            ("${PATH#*/}", "bin/tool.tar.gz"),
            ("${PATH##*/}", "tool.tar.gz"),
            ("${PATH%.*}", "org/bin/tool.tar"),
            ("${PATH%%.*}", "org/bin/tool"),
            ("${PATH%.zip}", "org/bin/tool.tar.gz"),
            ("${PATH/./-}", "org/bin/tool-tar.gz"),
            ("${PATH//${DOT}/-}", "org/bin/tool-tar-gz"),
            ("${PATH/${PATH##*/}/new}", "org/bin/new"),
            (r"${PATH//\//_}", "org_bin_tool.tar.gz"),
            (r#"${PATH//"/"/_}"#, "org_bin_tool.tar.gz"),
            (r"${GLOB#*\*}", "two?three"),
            (r"${GLOB/\?/!}", "one*two!three"),
            ("${UNICODE%?}", "caf"),
            ("${UNDEFINED:-${PATH##*/}}", "tool.tar.gz"),
        ] {
            assert_eq!(
                expand_value(expression, &vars).unwrap(),
                expected,
                "{expression}"
            );
        }
        assert!(expand_value("${PATH/missing}", &vars).is_err());
    }

    #[test]
    fn expands_quotes_escapes_and_defaults() {
        let vars = BTreeMap::from([
            ("A".to_string(), "hello world".to_string()),
            ("EMPTY".to_string(), "".to_string()),
        ]);
        assert_eq!(
            expand_words(
                r#"one "two three" 'four five' \$A $A ${MISSING:-fallback} ${EMPTY:+x} ${A:+y}"#,
                &vars
            )
            .unwrap(),
            vec![
                "one",
                "two three",
                "four five",
                "$A",
                "hello world",
                "fallback",
                "",
                "y"
            ]
        );
        assert_eq!(
            expand_value(r#""quoted" and \$A"#, &vars).unwrap(),
            "quoted and $A"
        );
        assert_eq!(
            expand_words(r#""a\b" a\b "a\$A""#, &vars).unwrap(),
            [r"a\b", "ab", "a$A"]
        );
        assert!(expand_words(r#"unterminated "quote"#, &vars).is_err());
        assert!(expand_words("${MISSING:?must be set}", &vars).is_err());
    }

    #[test]
    fn onbuild_can_defer_multiple_inline_files() {
        let instructions = parse(concat!(
            "ONBUILD COPY <<config.json <<-'readme.txt' /app/\n",
            "{}\nconfig.json\n",
            "\t$LITERAL\n\treadme.txt\n",
            "ENV TEXT=<<literal\n",
            "COPY <<123 /out\nbody\n123\n",
        ))
        .unwrap();
        assert_eq!(instructions.len(), 3);
        assert_eq!(
            instructions[0].args,
            "COPY <<config.json <<-'readme.txt' /app/"
        );
        let docs = &instructions[0].heredocs;
        assert_eq!(docs[0].marker, "config.json");
        assert_eq!(docs[0].content, "{}\n");
        assert_eq!(docs[1].marker, "readme.txt");
        assert_eq!(docs[1].content, "$LITERAL\n");
        assert!(!docs[1].expand);
        assert!(instructions[1].heredocs.is_empty());
        assert_eq!(instructions[2].heredocs[0].marker, "123");
    }

    #[test]
    fn parses_heredocs_with_quoting_and_tab_stripping() {
        let parsed = parse(
            "FROM alpine\nRUN <<EOF\necho $HOME\nEOF\nCOPY <<-'FILE' /out\n\tone\n\ttwo\n\tFILE\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "<<EOF");
        assert_eq!(parsed[1].heredocs.len(), 1);
        assert_eq!(parsed[1].heredocs[0].marker, "EOF");
        assert_eq!(parsed[1].heredocs[0].content, "echo $HOME\n");
        assert!(parsed[1].heredocs[0].expand);
        assert_eq!(parsed[2].keyword, "copy");
        assert_eq!(parsed[2].heredocs[0].content, "one\ntwo\n");
        assert!(!parsed[2].heredocs[0].expand);
        assert!(parsed[2].heredocs[0].strip_tabs);
    }

    #[test]
    fn skips_comment_lines_inside_continued_instructions_and_quoted_double_heredocs() {
        let parsed = parse(
            "FROM alpine\nRUN echo one \\\n# ignored comment\n  && echo two\nCOPY <<\"EOF\" /template\n${TEMPLATE}\nEOF\n",
        )
        .unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[1].keyword, "run");
        assert_eq!(parsed[1].args, "echo one   && echo two");
        assert_eq!(parsed[2].keyword, "copy");
        assert_eq!(parsed[2].heredocs[0].content, "${TEMPLATE}\n");
        assert!(!parsed[2].heredocs[0].expand);
    }

    #[test]
    fn rejects_unterminated_heredocs_and_unfinished_lines() {
        assert!(parse("FROM alpine\nRUN <<EOF\necho hi\n").is_err());
        assert!(parse("FROM alpine\nRUN echo hi \\\n").is_err());
    }

    #[test]
    fn ignores_shell_shift_operators_that_are_not_heredocs() {
        for command in ["echo $((1<<2))", "echo $((a<<B))", "echo $[x<<N]"] {
            let parsed = parse(&format!("FROM alpine\nRUN {command}\n")).unwrap();
            assert_eq!(parsed.len(), 2);
            assert!(parsed[1].heredocs.is_empty());
            assert_eq!(parsed[1].args, command);
        }
    }
}
