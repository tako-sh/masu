//! Compose interpolation never falls through to the embedding process.
use crate::{Result, Value, read};
use std::{collections::BTreeMap, path::Path};

pub type Environment = BTreeMap<String, String>;

pub(crate) fn interpolate(value: &mut Value, env: &Environment) -> Result<()> {
    match value {
        Value::String(s) if s.contains('$') => *s = expand(s, env, 0)?,
        Value::Object(map) => {
            for (key, item) in map {
                interpolate(item, env).map_err(|e| format!("{key}: {e}"))?;
            }
        }
        Value::Array(items) => {
            for item in items {
                interpolate(item, env)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn key_len(s: &str) -> usize {
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        return 0;
    }
    s.bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
        .count()
}

fn expand(mut input: &str, env: &Environment, depth: usize) -> Result<String> {
    if depth > 64 {
        return Err("interpolation nested too deeply".into());
    }
    let mut out = String::new();
    while let Some((before, rest)) = input.split_once('$') {
        out.push_str(before);
        if let Some(next) = rest.strip_prefix('$') {
            out.push('$');
            input = next;
        } else if let Some(body) = rest.strip_prefix('{') {
            let mut level = 1;
            let end = body
                .find(|c| {
                    match c {
                        '{' => level += 1,
                        '}' => level -= 1,
                        _ => {}
                    }
                    level == 0
                })
                .ok_or("unterminated variable expression")?;
            let (name, suffix) = body[..end].split_at(key_len(&body[..end]));
            if name.is_empty() {
                return Err("invalid variable name".into());
            }
            let value = env.get(name).map(String::as_str);
            if suffix.is_empty() {
                out.push_str(value.unwrap_or_default());
            } else {
                let op = suffix.strip_prefix(':').unwrap_or(suffix);
                let set = value.is_some() && (!suffix.starts_with(':') || value != Some(""));
                match op.as_bytes().first() {
                    Some(b'?') if !set => {
                        return Err(format!("missing required variable {name}").into());
                    }
                    Some(b'-') if !set => out.push_str(&expand(&op[1..], env, depth + 1)?),
                    Some(b'+') if set => out.push_str(&expand(&op[1..], env, depth + 1)?),
                    Some(b'+') => {}
                    Some(b'-' | b'?') => out.push_str(value.unwrap_or_default()),
                    _ => return Err(format!("invalid substitution for {name}").into()),
                }
            }
            input = &body[end + 1..];
        } else {
            let (key, next) = rest.split_at(key_len(rest));
            if key.is_empty() {
                out.push('$');
            } else if let Some(v) = env.get(key) {
                out.push_str(v);
            }
            input = next;
        }
    }
    out.push_str(input);
    Ok(out)
}

/// Read dotenv values using earlier entries and the supplied environment
/// (which takes precedence). Only entries from the file are returned.
pub fn read_env_file(path: impl AsRef<Path>, env: &Environment) -> Result<Environment> {
    let path = path.as_ref();
    let file = read(path)?;
    let mut scope = env.clone();
    let mut result = Environment::new();
    let mut lines = file.trim_start_matches('\u{feff}').lines().enumerate();
    while let Some((index, line)) = lines.next() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = || format!("{}:{}: invalid dotenv entry", path.display(), index + 1);
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let key = key.trim();
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(invalid().into());
        }
        let value = value.trim_start();
        let parsed = if let Some(quote @ ('\'' | '"')) = value.chars().next() {
            let mut value = &value[1..];
            let mut out = String::new();
            'quoted: loop {
                let mut chars = value.chars();
                while let Some(c) = chars.next() {
                    if c == quote {
                        let tail = chars.as_str().trim_start();
                        if !tail.is_empty() && !tail.starts_with('#') {
                            return Err(invalid().into());
                        }
                        break 'quoted;
                    }
                    if c == '\\' {
                        match chars.next().ok_or_else(invalid)? {
                            'n' if quote == '"' => out.push('\n'),
                            'r' if quote == '"' => out.push('\r'),
                            't' if quote == '"' => out.push('\t'),
                            c if c == quote || c == '\\' => out.push(c),
                            c => {
                                out.push('\\');
                                out.push(c);
                            }
                        }
                    } else {
                        out.push(c);
                    }
                }
                value = lines.next().ok_or_else(invalid)?.1;
                out.push('\n');
            }
            if quote == '\'' {
                out
            } else {
                expand(&out, &scope, 0)?
            }
        } else {
            expand(
                value.split_once(" #").map_or(value, |(v, _)| v.trim_end()),
                &scope,
                0,
            )?
        };
        if !env.contains_key(key) {
            scope.insert(key.into(), parsed.clone());
        }
        result.insert(key.into(), parsed);
    }
    Ok(result)
}

#[test]
fn substitutions_are_lazy_and_never_expand_a_value_twice() {
    let env = Environment::from([("EMPTY".into(), "".into()), ("X".into(), "$Y".into())]);
    assert_eq!(
        expand("$$X $X ${X:-${NO:?}} ${MISSING:-${X}}", &env, 0).unwrap(),
        "$X $Y $Y $Y"
    );
    assert_eq!(
        expand("${EMPTY-1}/${EMPTY:-2}/${EMPTY+3}/${EMPTY:+4}", &env, 0).unwrap(),
        "/2/3/"
    );
    assert!(expand("${EMPTY:?}", &env, 0).is_err());
    assert!(expand("${UNFINISHED", &env, 0).is_err());
}
