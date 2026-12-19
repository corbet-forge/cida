//! The settings of `fleet-wait`: environment variables, overlaid by a file of `KEY=VALUE` lines.
//!
//! The old tool sourced a bash file. This reads the assignment subset of it: `KEY=VALUE` (optionally after `export`), single and double quotes,
//! backslash escapes, `$NAME`, `${NAME}` and `${NAME:-word}` expansion from the settings read so far and the environment, a leading `~` in an
//! unquoted value, and `#` comments. Like the sourced file, a value in the file replaces one of the same name from the environment.

use std::collections::BTreeMap;

/// All settings by name.
#[derive(Debug, Default, Clone)]
pub struct Settings {
    vars: BTreeMap<String, String>,
}

impl Settings {
    /// The settings of the process environment alone.
    pub fn from_env() -> Settings {
        Settings {
            vars: std::env::vars().collect(),
        }
    }

    pub fn from_pairs<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Settings {
        Settings {
            vars: pairs.into_iter().collect(),
        }
    }

    /// The value of a setting; empty when unset (a bash `${NAME:-}`).
    pub fn get(&self, name: &str) -> &str {
        self.vars.get(name).map(String::as_str).unwrap_or("")
    }

    /// The value of a setting, or `default` when it is unset or empty (a bash `${NAME:-default}`).
    pub fn get_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        match self.get(name) {
            "" => default,
            v => v,
        }
    }

    /// The names that start with `prefix`, sorted.
    pub fn names_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.vars
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect()
    }

    pub fn set(&mut self, name: &str, value: String) {
        self.vars.insert(name.to_string(), value);
    }

    /// Reads the assignments of a config file text over these settings. Errors name the line.
    pub fn apply_file(&mut self, text: &str) -> Result<(), String> {
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line
                .strip_prefix("export ")
                .map(str::trim_start)
                .unwrap_or(line);
            let Some(eq) = line.find('=') else {
                return Err(format!("line {}: not a NAME=VALUE assignment", i + 1));
            };
            let name = &line[..eq];
            if name.is_empty()
                || name.starts_with(|c: char| c.is_ascii_digit())
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(format!("line {}: '{name}' is not a variable name", i + 1));
            }
            let value = self
                .parse_value(&line[eq + 1..])
                .map_err(|e| format!("line {}: {e}", i + 1))?;
            self.vars.insert(name.to_string(), value);
        }
        Ok(())
    }

    fn lookup(&self, name: &str) -> String {
        self.get(name).to_string()
    }

    /// One shell word: the value of an assignment.
    fn parse_value(&self, s: &str) -> Result<String, String> {
        let chars: Vec<char> = s.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            match c {
                ' ' | '\t' => {
                    // A comment may follow; anything else after the word would be a command in bash.
                    let rest: String = chars[i..].iter().collect();
                    let rest = rest.trim();
                    if rest.is_empty() || rest.starts_with('#') {
                        break;
                    }
                    return Err(
                        "text after the value (quote the value if it holds spaces)".to_string()
                    );
                }
                '\\' => {
                    if let Some(n) = chars.get(i + 1) {
                        out.push(*n);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                '\'' => {
                    let Some(end) = chars[i + 1..].iter().position(|c| *c == '\'') else {
                        return Err("an unterminated single quote".to_string());
                    };
                    out.extend(&chars[i + 1..i + 1 + end]);
                    i += end + 2;
                }
                '"' => {
                    i += 1;
                    loop {
                        match chars.get(i) {
                            None => return Err("an unterminated double quote".to_string()),
                            Some('"') => {
                                i += 1;
                                break;
                            }
                            Some('\\')
                                if matches!(chars.get(i + 1), Some('$' | '`' | '"' | '\\')) =>
                            {
                                out.push(chars[i + 1]);
                                i += 2;
                            }
                            Some('$') => i = self.expand(&chars, i, &mut out)?,
                            Some(c) => {
                                out.push(*c);
                                i += 1;
                            }
                        }
                    }
                }
                '$' => i = self.expand(&chars, i, &mut out)?,
                '~' if i == 0 && matches!(chars.get(1), None | Some('/')) => {
                    out.push_str(&self.lookup("HOME"));
                    i += 1;
                }
                '`' => return Err("command substitution is not supported".to_string()),
                _ => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        Ok(out)
    }

    /// Expands the `$` at `chars[i]` into `out`; returns the index after it.
    fn expand(&self, chars: &[char], i: usize, out: &mut String) -> Result<usize, String> {
        match chars.get(i + 1) {
            Some('{') => {
                let Some(end) = chars[i + 2..].iter().position(|c| *c == '}') else {
                    return Err("an unterminated ${".to_string());
                };
                let body: String = chars[i + 2..i + 2 + end].iter().collect();
                let (name, default) = match body.split_once(":-") {
                    Some((n, d)) => (n.to_string(), Some(d.to_string())),
                    None => (body.clone(), None),
                };
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("unsupported expansion ${{{body}}}"));
                }
                let v = self.lookup(&name);
                match (v.is_empty(), default) {
                    (true, Some(d)) => out.push_str(&d),
                    _ => out.push_str(&v),
                }
                Ok(i + 2 + end + 1)
            }
            Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
                let len = chars[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
                    .count();
                let name: String = chars[i + 1..i + 1 + len].iter().collect();
                out.push_str(&self.lookup(&name));
                Ok(i + 1 + len)
            }
            Some('(') => Err("command substitution is not supported".to_string()),
            _ => {
                out.push('$');
                Ok(i + 1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_home() -> Settings {
        Settings::from_pairs([("HOME".to_string(), "/home/u".to_string())])
    }

    #[test]
    fn reads_the_example_shape() {
        let mut s = with_home();
        s.apply_file(
            "# invented example\nFLEET_REPO=$HOME/src/example-infra\nFLEET_FORGE_TOKEN_CMD='cat \"$HOME/.config/fleet-wait/token\"'\nFLEET_HOST_hub=alice@hub.example.org\nFLEET_TRAIN_HOSTS=\"alice@node0.example.org alice@node1.example.org\"\nexport FLEET_LOCK_ROOT=\"${HOME}/.local/state/locks\" # a comment\nFLEET_STATE_DIR=~/state\nFLEET_EMPTY=\nFLEET_DEF=${FLEET_UNSET:-fallback}\n",
        )
        .unwrap();
        assert_eq!(s.get("FLEET_REPO"), "/home/u/src/example-infra");
        assert_eq!(
            s.get("FLEET_FORGE_TOKEN_CMD"),
            "cat \"$HOME/.config/fleet-wait/token\""
        );
        assert_eq!(s.get("FLEET_HOST_hub"), "alice@hub.example.org");
        assert_eq!(
            s.get("FLEET_TRAIN_HOSTS"),
            "alice@node0.example.org alice@node1.example.org"
        );
        assert_eq!(s.get("FLEET_LOCK_ROOT"), "/home/u/.local/state/locks");
        assert_eq!(s.get("FLEET_STATE_DIR"), "/home/u/state");
        assert_eq!(s.get("FLEET_EMPTY"), "");
        assert_eq!(s.get("FLEET_DEF"), "fallback");
    }

    #[test]
    fn a_later_line_sees_an_earlier_one_and_the_file_wins_over_the_environment() {
        let mut s = Settings::from_pairs([("FLEET_REPO".to_string(), "/env".to_string())]);
        s.apply_file("A=one\nB=${A}two\nFLEET_REPO=/file\n")
            .unwrap();
        assert_eq!(s.get("B"), "onetwo");
        assert_eq!(s.get("FLEET_REPO"), "/file");
    }

    #[test]
    fn refuses_what_is_not_an_assignment() {
        let mut s = with_home();
        assert!(s.apply_file("rm -rf x\n").is_err());
        assert!(s.apply_file("A=b c\n").is_err());
        assert!(s.apply_file("A=$(date)\n").is_err());
        assert!(s.apply_file("A='open\n").is_err());
    }
}
