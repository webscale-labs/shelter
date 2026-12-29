//! The custom domains of production sites, which only server admins set: a proof that a maintainer owns
//! one would need a DNS client.
//!
//! A name is stored as browsers send it, so in lower case and as Punycode. That is also how people see
//! it: `xn--pple-43d.example` can't pass for `apple.example`.
//!
//! Whoever controls the DNS of a custom domain can take its place, and so sign in as readers who open
//! it. A pass of a reader works on the host that set it only, so none of them works after the domain is
//! gone here, or belongs to another site.

use reqwest::Url;
use sea_orm::{ConnectionTrait as _, SqlErr};
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::query::{exists, statement};
use crate::server::site_listener::{Domains, is_domain};
use crate::server::sites::{HostingSettings, maintained, no_site, settings_of};

/// Bytes of a domain name in DNS.
const MAX_DOMAIN: usize = 253;

/// Bytes of a name that someone typed, which may be longer than its Punycode.
const MAX_TYPED: usize = 4 * MAX_DOMAIN;

/// The custom domain that `text` means, unless it is none, or one of `domains`.
fn custom_domain(domains: &Domains, text: &str) -> Option<String> {
    let text = text.trim();
    let name = text.strip_suffix('.').unwrap_or(text);
    let plain =
        |byte: u8| byte.is_ascii_alphanumeric() || !byte.is_ascii() || b"-.".contains(&byte);
    if name.len() > MAX_TYPED || !name.bytes().all(plain) {
        return None;
    }
    // Reads the name as a browser does: other scripts, and each way to write an IP address.
    let url = Url::parse(&format!("https://{name}/")).ok()?;
    let domain = url.domain()?;
    let allowed = domain.len() <= MAX_DOMAIN && is_domain(domain) && !domains.has(domain);
    allowed.then(|| domain.to_owned())
}

/// Whether `name` is the custom domain of a site. This costs one lookup in an index at most, as a proxy
/// asks for each unknown name that a client sends.
pub async fn is_custom(state: &AppState, name: &str) -> ApiResult<bool> {
    let domain = (state.hosting.as_ref()).and_then(|domains| custom_domain(domains, name));
    let Some(domain) = domain else {
        return Ok(false);
    };
    let sql = "SELECT 1 FROM site_environments WHERE domain = ?";
    Ok(exists(&state.db, sql, [domain.into()]).await?)
}

/// Sets the custom domain of production of the project at `path`. An empty one removes it.
#[treat::rpc(browser)]
pub async fn set_custom_domain(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    domain: String,
) -> ApiResult<HostingSettings> {
    let user = viewer.user();
    let project = maintained(state, user, &path).await?;
    if !user.is_admin {
        return Err(ApiError::forbidden(
            "Only server admins can set a custom domain",
        ));
    }
    let domains = state.hosting.as_ref().ok_or_else(no_site)?;
    let name = match domain.trim() {
        "" => None,
        text => Some(custom_domain(domains, text).ok_or_else(|| {
            ApiError::bad_request(
                "bad_domain",
                "Use a full domain name that is not below Shelter's own domains.",
            )
        })?),
    };
    let sql =
        "UPDATE site_environments SET domain = ? WHERE project_id = ? AND proposal_id IS NULL";
    let of = [name.clone().into(), project.id.as_str().into()];
    let changed = match state.db.execute_raw(statement(sql, of)).await {
        Err(err) if matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
            return Err(ApiError::conflict(
                "domain_taken",
                "This domain belongs to another site.",
            ));
        }
        changed => changed?,
    };
    if changed.rows_affected() == 0 {
        return Err(no_site());
    }
    tracing::info!(project = path, user = %user.id, domain = name, "changed the domain of a site");
    state.live.touch(&project.path).await;
    settings_of(state, user, &project).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domains(origin: &str) -> Domains {
        let [preview, production] = ["previews.example.net", "sites.example.org"];
        Domains::new(preview.to_owned(), production.to_owned(), origin).unwrap()
    }

    #[test]
    fn a_custom_domain_is_stored_as_browsers_send_it() {
        let domains = domains("https://shelter.example.com");
        let label = "a".repeat(63);
        let longest = format!("{label}.{label}.{label}.{}", "a".repeat(61));
        assert_eq!(longest.len(), MAX_DOMAIN);
        for (text, name) in [
            ("www.example.com", "www.example.com"),
            ("example.com", "example.com"),
            ("  WWW.Example.COM. ", "www.example.com"),
            ("b\u{fc}cher.example", "xn--bcher-kva.example"),
            ("B\u{dc}CHER.example", "xn--bcher-kva.example"),
            ("bu\u{308}cher.example", "xn--bcher-kva.example"),
            ("XN--BCHER-KVA.example", "xn--bcher-kva.example"),
            ("\u{430}pple.example", "xn--pple-43d.example"),
            ("www\u{3002}example\u{3002}com", "www.example.com"),
            // Only a part of one of Shelter's names, but not below it.
            ("notshelter.example.com", "notshelter.example.com"),
            ("shelter.example.com.example", "shelter.example.com.example"),
            (&longest, &longest),
        ] {
            assert_eq!(custom_domain(&domains, text).as_deref(), Some(name));
        }
    }

    #[test]
    fn what_is_no_domain_of_a_site_is_refused() {
        let domains = domains("https://Shelter.example.com:8443");
        let label = "a".repeat(63);
        let long_name = format!("{label}.{label}.{label}.{}", "a".repeat(62));
        assert_eq!(long_name.len(), MAX_DOMAIN + 1);
        let long_label = format!("{label}a.example");
        // Each letter alone has two bytes, and all of them more than DNS allows as Punycode.
        let long_text = "\u{fc}.".repeat(MAX_TYPED / 3 + 1) + "example";
        for text in [
            "",
            ".",
            "example",
            "localhost",
            "*.example.com",
            "www.*.com",
            "www.example.com:443",
            "https://www.example.com",
            "www.example.com/a",
            "user@www.example.com",
            "www.example.com..",
            "www..example.com",
            ".example.com",
            "-a.example.com",
            "a-.example.com",
            "a_b.example.com",
            "a b.example.com",
            "a%2eb.example.com",
            "a\0.example.com",
            "a.example\n.com",
            "xn--.example",
            "xn--a.example",
            // Letters that become others in a name: `/`, `:`, and a dot at the end.
            "www.example.com\u{ff0f}a",
            "www.example.com\u{ff1a}443",
            "www.example.com.\u{3002}",
            "192.0.2.1",
            "192.0.2.1.",
            "0xc0.0.2.1",
            "192.513",
            "\u{ff11}92.0.2.1",
            "[2001:db8::1]",
            "2001:db8::1",
            "www.example.1",
            "shelter.example.com",
            "SHELTER.example.com.",
            "www.shelter.example.com",
            "previews.example.net",
            "a.previews.example.net",
            "a.b.sites.example.org",
            "a.\u{ff53}ites.example.org",
            &long_name,
            &long_label,
            &long_text,
        ] {
            assert_eq!(custom_domain(&domains, text), None, "{text}");
        }
    }

    /// Everything of a development server is below `localhost`.
    #[test]
    fn a_server_on_localhost_can_have_custom_domains_there() {
        let domains = domains("http://localhost:7070");
        let read = custom_domain(&domains, "www.localhost");
        assert_eq!(read.as_deref(), Some("www.localhost"));
        assert_eq!(custom_domain(&domains, "localhost"), None);
    }
}
