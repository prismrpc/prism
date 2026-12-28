//! Replaces `${NAME}` in text values of the configuration file with environment variables.
//!
//! This keeps secrets such as the API keys of providers out of the file. It happens after the file
//! is parsed, so a value cannot break its syntax or add settings. Values are used as they are,
//! `${` in them has no meaning. `$${` in the file is a literal `${`.

use super::unknown::{Segment, SettingPath};
use crate::utils::mask;
use config::{ConfigError, Value, ValueKind};
use std::ffi::OsString;

/// Settings of a file in which variables were replaced.
#[derive(Debug, Default)]
pub(super) struct Replaced(Vec<ReplacedText>);

#[derive(Debug)]
struct ReplacedText {
    /// With the values of the variables
    text: String,
    /// The same with `${NAME}`, for error messages and logs
    shown: String,
}

/// Replaces the variables in all text values, also in lists and nested sections.
///
/// From then on, [`mask::mask_url`] and [`mask::mask_variables`] show the names instead of the
/// values.
///
/// # Errors
///
/// Returns an error that names all settings with missing or empty variables. It never contains a
/// value.
pub(super) fn replace(
    file: &mut Value,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<Replaced, ConfigError> {
    let mut replaced = Replaced::default();
    let mut errors = Vec::new();
    replace_in(file, &mut SettingPath::default(), &variable, &mut replaced.0, &mut errors);

    if !errors.is_empty() {
        errors.sort();
        return Err(ConfigError::Message(errors.join(". ")));
    }
    for ReplacedText { text, shown } in &replaced.0 {
        mask::show_instead(text, shown);
    }
    Ok(replaced)
}

fn replace_in(
    value: &mut Value,
    path: &mut SettingPath,
    variable: &impl Fn(&str) -> Option<OsString>,
    replaced: &mut Vec<ReplacedText>,
    errors: &mut Vec<String>,
) {
    match &mut value.kind {
        ValueKind::Table(table) => {
            for (key, value) in table.iter_mut() {
                path.0.push(Segment::Key(key.clone()));
                replace_in(value, path, variable, replaced, errors);
                path.0.pop();
            }
        }
        ValueKind::Array(list) => {
            for (index, value) in list.iter_mut().enumerate() {
                path.0.push(Segment::Index(index));
                replace_in(value, path, variable, replaced, errors);
                path.0.pop();
            }
        }
        ValueKind::String(text) if text.contains("${") => match parse(text, variable) {
            Ok(parts) => {
                let new_text: String = parts.iter().map(Part::value).collect();
                if parts.iter().any(|part| matches!(part, Part::Variable { .. })) {
                    replaced.push(ReplacedText { text: new_text.clone(), shown: show(&parts) });
                }
                *text = new_text;
            }
            Err(error) => errors.push(format!("{path}: {error}")),
        },
        _ => {}
    }
}

enum Part<'a> {
    Text(&'a str),
    Variable { name: &'a str, value: String },
}

impl Part<'_> {
    fn value(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Variable { value, .. } => value,
        }
    }
}

fn parse<'a>(
    mut text: &'a str,
    variable: &impl Fn(&str) -> Option<OsString>,
) -> Result<Vec<Part<'a>>, String> {
    let mut parts = Vec::new();
    while let Some(start) = text.find("${") {
        if let Some(before) = text[..start].strip_suffix('$') {
            parts.extend([Part::Text(before), Part::Text("${")]);
            text = &text[start + 2..];
            continue;
        }

        let (name, rest) = text[start + 2..]
            .split_once('}')
            .filter(|(name, _)| is_variable_name(name))
            .ok_or(
                "${ must be followed by the name of a variable and }. Write $${ for a literal ${",
            )?;
        let value = variable(name)
            .ok_or_else(|| format!("the environment variable {name} is not set"))?
            .into_string()
            .map_err(|_| format!("the environment variable {name} is not valid UTF-8"))?;
        if value.trim().is_empty() {
            return Err(format!("the environment variable {name} is empty"));
        }

        parts.extend([Part::Text(&text[..start]), Part::Variable { name, value }]);
        text = rest;
    }
    parts.push(Part::Text(text));
    Ok(parts)
}

fn is_variable_name(name: &str) -> bool {
    !name.is_empty() &&
        !name.starts_with(|c: char| c.is_ascii_digit()) &&
        name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Returns the text with `${NAME}` instead of the values. Credentials that are written directly
/// into a URL are masked.
fn show(parts: &[Part]) -> String {
    let names = |part: &Part| match part {
        Part::Text(text) => (*text).to_string(),
        Part::Variable { name, .. } => format!("${{{name}}}"),
    };
    let is_url = parts.iter().map(Part::value).collect::<String>().contains("://");
    let has_text = parts.iter().any(|part| matches!(part, Part::Text(text) if !text.is_empty()));
    if !is_url || !has_text {
        return parts.iter().map(names).collect();
    }

    // The URL has to stay valid until it is masked, so names cannot be in it yet
    let mut url = String::new();
    let mut placeholders = Vec::new();
    for part in parts {
        let Part::Variable { value, .. } = part else {
            url.push_str(part.value());
            continue;
        };
        let number = placeholders.len();
        let letter = char::from(b'a' + u8::try_from(number % 26).unwrap_or_default());
        let placeholder = if value.parse::<u16>().is_ok() {
            (64_000 + number).to_string() // Can be a port
        } else if let Some((scheme, _)) = value.split_once("://") {
            format!("{scheme}://zq{letter}")
        } else {
            format!("zq{letter}")
        };
        url.push_str(&placeholder);
        placeholders.push((placeholder, names(part)));
    }
    placeholders
        .iter()
        .fold(mask::mask_url(&url), |url, (placeholder, name)| url.replace(placeholder, name))
}

impl Replaced {
    /// Hides the values of settings in an error, which can quote a setting that has the wrong type.
    ///
    /// The names of variables are shown instead of their values. Texts that are written directly
    /// into the file or into a variable such as `PRISM_UPSTREAMS__PROVIDERS` are left out.
    pub(super) fn hide_in(&self, error: ConfigError) -> ConfigError {
        let is_only_a_variable = |quoted: &str| {
            self.0.iter().any(|ReplacedText { text, shown }| {
                let is_name = shown
                    .strip_prefix("${")
                    .and_then(|rest| rest.strip_suffix('}'))
                    .is_some_and(is_variable_name);
                let is_text = [text.clone(), text.to_lowercase()]
                    .iter()
                    .any(|text| format!("{text:?}") == quoted);
                is_name && is_text
            })
        };
        let message = error.to_string();
        let without_texts = remove_texts(&message, is_only_a_variable);
        let error = if without_texts == message {
            error
        } else {
            ConfigError::Message(without_texts)
        };

        let mut forms = Vec::new();
        for ReplacedText { text, shown } in &self.0 {
            // Some errors have the text as `{:?}`, and those about booleans have it in lowercase
            for text in [text.clone(), text.to_lowercase()] {
                // Not the same as `escape_debug`, which also escapes single quotes
                let quoted = format!("{text:?}");
                forms.push((quoted[1..quoted.len() - 1].to_string(), shown));
                forms.push((text, shown));
            }
        }
        // A text can be a part of a longer one, whose rest would stay visible
        forms.sort_by_key(|(form, _)| std::cmp::Reverse(form.len()));

        let original = error.to_string();
        let hidden = forms
            .iter()
            .fold(original.clone(), |message, (form, shown)| replace_word(&message, form, shown));
        if hidden == original {
            error
        } else {
            ConfigError::Message(hidden)
        }
    }
}

/// Removes the texts that an error about a wrong type quotes, except for those to `keep`.
///
/// Such errors look like `invalid type: string "abc", expected an integer`.
fn remove_texts(message: &str, keep: impl Fn(&str) -> bool) -> String {
    const START: &str = "string \"";
    let mut result = String::new();
    let mut rest = message;
    while let Some(position) = rest.find(START) {
        let quoted = &rest[position + START.len() - 1..];
        let mut is_escaped = false;
        let end = quoted[1..].find(|c: char| {
            let is_end = c == '"' && !is_escaped;
            is_escaped = c == '\\' && !is_escaped;
            is_end
        });
        let (quoted, after) = quoted.split_at(end.map_or(quoted.len(), |end| end + 2));

        result.push_str(&rest[..position]);
        result.push_str("string");
        if keep(quoted) {
            result.push(' ');
            result.push_str(quoted);
        }
        rest = after;
    }
    result + rest
}

/// Replaces `word` where it is not a part of a longer one, because a value can be a single letter.
fn replace_word(message: &str, word: &str, new: &str) -> String {
    let mut result = String::new();
    let mut end = 0;
    for (start, _) in message.match_indices(word) {
        let is_letter = |c: char| c.is_alphanumeric() || c == '_';
        let is_part = message[..start].ends_with(is_letter) ||
            message[start + word.len()..].starts_with(is_letter);
        if !is_part {
            result.push_str(&message[end..start]);
            result.push_str(new);
            end = start + word.len();
        }
    }
    result.push_str(&message[end..]);
    result
}

/// Writes every `${` as `$${`, so that a configuration with these values can be loaded again.
#[must_use]
pub fn escape(text: &str) -> String {
    text.replace("${", "$${")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::AppConfig, utils::mask_url};
    use config::{Config, File, FileFormat};

    const KEY: &str = "short";

    fn variable(name: &str) -> Option<OsString> {
        let value = match name {
            "KEY" | "_key2" => KEY,
            "URL" => "https://b.io/v2/short",
            "HOST" => "node",
            "PORT" => "8545",
            "SYNTAX" => "a\"\nb = ${KEY}",
            "QUOTES" => "Pa'ss\"wd",
            "EMPTY" => "",
            "SPACE" => " \n",
            #[cfg(unix)]
            "INVALID" => {
                return Some(std::os::unix::ffi::OsStringExt::from_vec(vec![0x73, 0xff]));
            }
            _ => return None,
        };
        Some(value.into())
    }

    fn replace_in_toml(toml: &str) -> Result<(Config, Replaced), String> {
        let mut file = Config::builder()
            .add_source(File::from_str(toml, FileFormat::Toml))
            .build()
            .unwrap();
        let replaced = replace(&mut file.cache, variable).map_err(|e| e.to_string())?;
        Ok((file, replaced))
    }

    fn replace_text(text: &str) -> Result<String, String> {
        let (file, _) = replace_in_toml(&format!("a = '{text}'"))?;
        Ok(file.get_string("a").unwrap())
    }

    #[test]
    fn test_variables_are_replaced_in_all_text_values() {
        let (file, _) = replace_in_toml(
            "a = \"${KEY}\"\nnumber = 1\n[b]\nc = [\"x\", \"${KEY}-${_key2}\"]\n\
             [[list]]\n\"${KEY}\" = \"name\"\n# ${MISSING}\n",
        )
        .unwrap();
        assert_eq!(file.get_string("a").unwrap(), KEY);
        assert_eq!(file.get_string("b.c[1]").unwrap(), "short-short");
        assert_eq!(file.get_int("number").unwrap(), 1);
        assert!(file.cache.to_string().contains("${KEY} => name"), "names of settings stay");
    }

    #[test]
    fn test_only_the_syntax_with_braces_is_replaced() {
        for (text, expected) in [
            ("$KEY {KEY} $", "$KEY {KEY} $"),
            ("$${KEY}", "${KEY}"),
            ("$${", "${"),
            ("$$${KEY}", "$${KEY}"),
            ("a$${b}/${KEY}/$${KEY}", "a${b}/short/${KEY}"),
            ("${SYNTAX}", "a\"\nb = ${KEY}"),
        ] {
            assert_eq!(replace_text(text).as_deref(), Ok(expected), "{text}");
        }
        for text in ["${", "${}", "${KEY", "${1A}", "${A B}", "${file:/run/key}", "${KEY:-x}"] {
            let error = replace_text(text).unwrap_err();
            assert!(error.starts_with("a: ${ must be followed"), "{error}");
        }
        for text in ["${KEY}", "$${", "$$", "a"] {
            assert_eq!(replace_text(&escape(text)).as_deref(), Ok(text));
        }
    }

    #[test]
    fn test_errors_name_every_setting_and_variable_but_no_value() {
        let error = replace_in_toml(
            "ok = \"${KEY}\"\n[[a.list]]\nurl = \"https://${KEY}/${MISSING}\"\n\
             [b]\nc = \"${EMPTY}\"\nd = \"${SPACE}\"\n",
        )
        .unwrap_err();
        assert_eq!(
            error,
            "a.list[0].url: the environment variable MISSING is not set. \
             b.c: the environment variable EMPTY is empty. \
             b.d: the environment variable SPACE is empty"
        );
        #[cfg(unix)]
        assert_eq!(
            replace_text("${INVALID}").unwrap_err(),
            "a: the environment variable INVALID is not valid UTF-8"
        );
    }

    #[test]
    fn test_masked_urls_have_names_instead_of_values() {
        let masked = |text: &str| mask_url(&replace_text(text).unwrap());
        for text in [
            "https://a.io/v2/${KEY}",
            "https://a.io/${KEY}/mainnet?a=${KEY}&b=${_key2}",
            "https://${KEY}.eth.a.io/",
            "http://${HOST}:${PORT}/rpc",
            "${URL}",
            "${URL}/${KEY}",
        ] {
            assert_eq!(masked(text), text);
        }

        for text in [
            "https://me:literal@a.io/0123456789abcdef/${KEY}",
            "https://a.io/0123456789abcdef-${KEY}",
            "https://${KEY}:literal@a.io/0123456789abcdef",
            "${URL}/0123456789abcdef?key=literal",
            "https://${KEY}:${KEY}",
        ] {
            let shown = masked(text);
            for secret in ["literal", "0123456789abcdef", KEY] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    #[test]
    fn test_errors_about_a_wrong_type_do_not_contain_the_value() {
        for setting in
            ["server.bind_port", "auth.enabled", "consensus.dispute_behavior", "scoring.weights"]
        {
            for (name, value) in [("KEY", "short"), ("SYNTAX", "b = "), ("QUOTES", "a'ss")] {
                let (file, replaced) =
                    replace_in_toml(&format!("{setting} = '${{{name}}}'")).unwrap();
                let error = file.try_deserialize::<AppConfig>().unwrap_err();
                assert!(error.to_string().contains(value), "{error}");

                let hidden = replaced.hide_in(error).to_string();
                assert!(hidden.contains(&format!("${{{name}}}")), "{hidden}");
                assert!(!hidden.contains(value), "{hidden}");
            }
        }

        let (file, replaced) = replace_in_toml(
            "[[upstreams.providers]]\nname = '${HOST}'\nchain_id = 1\nhttps_url = ''\n\
             [[upstreams.providers]]\nchain_id = '${HOST}-${KEY}'",
        )
        .unwrap();
        let error = replaced.hide_in(file.try_deserialize::<AppConfig>().unwrap_err()).to_string();
        assert!(error.starts_with("invalid type: string, expected"), "{error}");

        assert_eq!(
            replace_word("invalid \"a\" for `a_b`, a", "a", "${X}"),
            "invalid \"${X}\" for `a_b`, ${X}"
        );
    }

    #[test]
    fn test_configuration_uses_the_environment() {
        let load = |toml: &str| {
            let mut file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
            std::io::Write::write_all(&mut file, toml.as_bytes()).unwrap();
            AppConfig::from_file(file.path())
        };
        // Cargo sets this variable
        let provider = "[[upstreams.providers]]\nname = \"a\"\nchain_id = 1\n\
                        https_url = \"https://a.io/${CARGO_PKG_NAME}\"\n";
        let config = load(provider).unwrap();
        assert_eq!(config.upstreams.providers[0].https_url, "https://a.io/prism-core");
        assert_eq!(config.unknown_settings, [""; 0]);
        assert_eq!(
            mask_url(&config.to_legacy_upstreams()[0].url),
            "https://a.io/${CARGO_PKG_NAME}"
        );

        let error = load(&provider.replace("CARGO_PKG_NAME", "PRISM_TEST_MISSING")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "upstreams.providers[0].https_url: the environment variable PRISM_TEST_MISSING is not \
             set"
        );

        let error = load("[server]\nbind_port = \"${CARGO_PKG_NAME}\"").unwrap_err().to_string();
        assert!(error.contains("${CARGO_PKG_NAME}") && !error.contains("prism-core"), "{error}");
    }
}
