use serde::Serialize;

use crate::{BuildError, Result};

pub(crate) fn parse_octal_mode(raw: &str) -> Result<u32> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 4 || !raw.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(BuildError::new(format!(
            "expected an octal file mode, got '{raw}'"
        )));
    }
    u32::from_str_radix(raw, 8).map_err(|_| BuildError::new(format!("invalid octal mode '{raw}'")))
}

// Retain the numeric representation of octal modes in stage COPY cache keys.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub(crate) enum Chmod {
    Octal(u32),
    Symbolic(Vec<Change>),
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Change {
    operator: char,
    mask: u32,
    bits: u32,
    conditional_x: bool,
    copy_shift: Option<u8>,
}

impl Chmod {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.bytes().all(|b| b.is_ascii_digit()) {
            return parse_octal_mode(raw).map(Self::Octal);
        }
        let invalid = || BuildError::new(format!("invalid symbolic --chmod mode '{raw}'"));
        let mut changes = Vec::new();
        for clause in raw.split(',') {
            let operators = ['+', '-', '='];
            let (who, mut actions) = clause.split_at(clause.find(operators).ok_or_else(invalid)?);
            let mut mask = 0;
            for class in who.chars() {
                mask |= match class {
                    'u' => 0o4700,
                    'g' => 0o2070,
                    'o' => 0o0007,
                    'a' => 0o6777,
                    _ => return Err(invalid()),
                };
            }
            if who.is_empty() {
                mask = 0o6777;
            }
            // A clause can chain operations on the same classes, e.g. u+r-w.
            while let Some(operator) = actions.chars().next() {
                let rest = &actions[1..];
                let permissions;
                (permissions, actions) = rest.split_at(rest.find(operators).unwrap_or(rest.len()));
                let copy_shift = match permissions {
                    "u" => Some(6),
                    "g" => Some(3),
                    "o" => Some(0),
                    _ => None,
                };
                let mut change = Change {
                    operator,
                    mask,
                    bits: 0,
                    conditional_x: false,
                    copy_shift,
                };
                if copy_shift.is_some() {
                    change.mask &= 0o777;
                } else {
                    for permission in permissions.chars() {
                        match permission {
                            'r' => change.bits |= 0o444,
                            'w' => change.bits |= 0o222,
                            'x' => change.bits |= 0o111,
                            'X' => change.conditional_x = true,
                            's' => change.bits |= 0o6000,
                            't' => {
                                if mask & 0o6000 != 0 {
                                    change.mask |= 0o1000;
                                    change.bits |= 0o1000;
                                }
                            }
                            _ => return Err(invalid()),
                        }
                    }
                }
                changes.push(change);
            }
        }
        Ok(Self::Symbolic(changes))
    }

    pub(crate) fn apply(&self, original: u32, is_dir: bool) -> u32 {
        let changes = match self {
            Self::Octal(value) => return *value,
            Self::Symbolic(changes) => changes,
        };
        let mut mode = original & 0o7777;
        for change in changes {
            // X tests the source, but u/g/o copy the permissions as modified
            // by prior actions in this expression.
            let mut bits = change.bits;
            if change.conditional_x && (is_dir || original & 0o111 != 0) {
                bits |= 0o111;
            }
            if let Some(shift) = change.copy_shift {
                bits = ((mode >> shift) & 7) * 0o111;
            }
            bits &= change.mask;
            match change.operator {
                '+' => mode |= bits,
                '-' => mode &= !bits,
                '=' => mode = (mode & !change.mask) | bits,
                _ => unreachable!(),
            }
        }
        mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbolic_permissions_use_original_execute_bits_and_current_class_bits() -> Result<()> {
        for (raw, original, dir, expected) in [
            ("+x", 0o644, false, 0o755),
            ("u=rwX,go=rX", 0o600, false, 0o644),
            ("u=rwX,go=rX", 0o601, false, 0o755),
            ("u=rwX,go=rX", 0o600, true, 0o755),
            ("a-x,a+X", 0o500, false, 0o511),
            ("u=x,g+X", 0o644, false, 0o144),
            ("u+rw,g=u,o=g", 0o400, false, 0o666),
            ("u+r-w+x,g=,o=", 0o644, false, 0o500),
            ("ug+s,+t", 0o755, true, 0o7755),
            ("a=rw", 0o7777, false, 0o1666),
        ] {
            assert_eq!(Chmod::parse(raw)?.apply(original, dir), expected, "{raw}");
        }
        for raw in ["", "8", "77777", "rw", "u", "a+q", "g=rru", "u=rx,", ",+x"] {
            assert!(Chmod::parse(raw).is_err(), "{raw}");
        }
        Ok(())
    }
}
