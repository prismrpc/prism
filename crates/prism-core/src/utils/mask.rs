//! Hides credentials in URLs before they are logged or shown.

use parking_lot::RwLock;
use std::collections::BTreeMap;
use url::{Host, Url};

/// Replaces a secret completely.
pub const MASKED: &str = "***";

const SENSITIVE_PARAMETERS: [&str; 5] = ["key", "token", "secret", "password", "auth"];

/// Texts from the configuration file that contain environment variables, and what to show instead.
///
/// It is global, because a URL is shown in many places that only know the URL, and because the
/// value of a variable can be too short or too simple to be recognized as a key.
static WITH_VARIABLES: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());

/// Lets [`mask_url`] and [`mask_variables`] return `shown` for this text.
pub(crate) fn show_instead(text: &str, shown: &str) {
    WITH_VARIABLES.write().insert(text.to_string(), shown.to_string());
}

/// Returns a setting with `${NAME}` instead of the values of environment variables, if it has some
/// from the configuration file. Other settings are returned as they are.
#[must_use]
pub fn mask_variables(setting: &str) -> String {
    WITH_VARIABLES.read().get(setting).map_or(setting, String::as_str).to_string()
}

/// Hides the parts of a URL that can be credentials.
///
/// If the URL is from the configuration file and contains environment variables such as
/// `${ALCHEMY_KEY}`, their names are shown.
///
/// Providers accept API keys in the path, in the query, as the username and as a subdomain. All
/// of these are masked, but the provider stays recognizable. Of long keys in the path the first
/// and last four characters are kept, to tell several keys apart.
///
/// ```
/// use prism_core::utils::mask_url;
///
/// assert_eq!(
///     mask_url("https://mainnet.infura.io/v3/0123456789abcdef0123456789abcdef"),
///     "https://mainnet.infura.io/v3/0123...cdef"
/// );
/// ```
#[must_use]
pub fn mask_url(url: &str) -> String {
    if let Some(shown) = WITH_VARIABLES.read().get(url) {
        return shown.clone();
    }

    let Ok(mut parsed) = Url::parse(url) else {
        return "[invalid-url]".to_string();
    };

    // The setters fail only for URLs without a host, which have no credentials
    if !parsed.username().is_empty() {
        let _ = parsed.set_username(MASKED);
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some(MASKED));
    }

    if let Some(Host::Domain(domain)) = parsed.host() {
        let masked = mask_parts(domain, '.', |label| label.len() >= 20 && looks_like_key(label));
        let _ = parsed.set_host(Some(&masked));
    }

    if !parsed.cannot_be_a_base() {
        let masked = mask_parts(parsed.path(), '/', looks_like_key);
        parsed.set_path(&masked);
    }

    if parsed.query().is_some() {
        let parameters: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(name, value)| {
                let lowercase = name.to_lowercase();
                let is_secret = SENSITIVE_PARAMETERS.iter().any(|s| lowercase.contains(s)) ||
                    looks_like_key(&value);
                (
                    name.into_owned(),
                    if is_secret {
                        MASKED.to_string()
                    } else {
                        value.into_owned()
                    },
                )
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(parameters);
    }

    parsed.to_string()
}

/// Returns whether a URL has parts that [`mask_url`] replaced, so that it cannot work.
///
/// ```
/// use prism_core::utils::is_masked_url;
///
/// assert!(is_masked_url("https://mainnet.infura.io/v3/0123...cdef"));
/// assert!(!is_masked_url("https://mainnet.infura.io/v3/0123456789abcdef0123456789abcdef"));
/// ```
#[must_use]
pub fn is_masked_url(url: &str) -> bool {
    // As in `mask_parts`
    let is_shortened = |part: &str| {
        part.split_once("...")
            .is_some_and(|(start, end)| start.len() == 4 && end.len() == 4)
    };
    let path = url.split(['?', '#']).next().unwrap_or(url);
    url.contains(MASKED) || path.split('/').any(is_shortened)
}

/// Long parts, and shorter ones with digits, are more likely keys than names such as `mainnet`.
fn looks_like_key(part: &str) -> bool {
    part.len() >= 16 || (part.len() >= 8 && part.contains(|c: char| c.is_ascii_digit()))
}

fn mask_parts(text: &str, separator: char, is_secret: impl Fn(&str) -> bool) -> String {
    let parts: Vec<String> = text
        .split(separator)
        .map(|part| {
            if !is_secret(part) {
                part.to_string()
            } else if separator == '/' && part.len() > 20 && part.is_ascii() {
                format!("{}...{}", &part[..4], &part[part.len() - 4..])
            } else {
                MASKED.to_string()
            }
        })
        .collect();
    parts.join(&separator.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn test_keys_are_masked_wherever_providers_accept_them() {
        for (url, expected) in [
            (format!("https://a.io/v3/{KEY}"), "https://a.io/v3/0123...4567"),
            (format!("https://a.io/{KEY}/"), "https://a.io/0123...4567/"),
            (format!("wss://a.io/{KEY}/mainnet"), "wss://a.io/0123...4567/mainnet"),
            (format!("https://{KEY}.eth.a.io/"), "https://***.eth.a.io/"),
            (format!("https://{KEY}@a.io/"), "https://***@a.io/"),
            ("https://me:pw@a.io/".to_string(), "https://***:***@a.io/"),
            ("https://a.io/v2/shortkey12345".to_string(), "https://a.io/v2/***"),
            (
                "https://a.io/?dkey=abc&network=eth".to_string(),
                "https://a.io/?dkey=***&network=eth",
            ),
            (format!("https://a.io/?id={KEY}"), "https://a.io/?id=***"),
        ] {
            assert_eq!(mask_url(&url), expected, "{url}");
            assert!(is_masked_url(expected) && !is_masked_url(&url), "{url}");
        }
    }

    #[test]
    fn test_urls_without_credentials_are_unchanged() {
        for url in [
            "https://rpc.mevblocker.io/fast",
            "https://eth-mainnet.g.alchemy.com/v2/YOUR_API_KEY",
            "http://127.0.0.1:8545/",
            "http://[::1]:8545/ext/bc/C/rpc",
            "https://ethereum-rpc.publicnode.com/",
        ] {
            assert_eq!(mask_url(url), url);
            assert!(!is_masked_url(url), "{url}");
        }
    }

    #[test]
    fn test_invalid_url_is_not_shown() {
        assert_eq!(mask_url("a.io/v3/secret"), "[invalid-url]");
    }
}
