use crate::{FontFerryError, Result};
use std::net::IpAddr;
use url::Url;

pub fn parse_public_https(raw: &str) -> Result<Url> {
    // The URL parser normalizes whitespace, separators and empty userinfo.
    let authority = raw
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .and_then(|_| raw[8..].split(['/', '?', '#']).next());
    if raw.trim() != raw
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
        || authority.is_none_or(|s| s.is_empty() || s.contains('@') || s.ends_with(':'))
    {
        return Err(FontFerryError::DownloadRejected(
            "invalid public HTTPS URL".into(),
        ));
    }
    let url =
        Url::parse(raw).map_err(|_| FontFerryError::DownloadRejected("invalid URL".into()))?;
    validate_public_https(&url)?;
    Ok(url)
}

pub fn validate_repository(repository: &str) -> Result<()> {
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if repository
        .split_once('/')
        .is_some_and(|(owner, name)| valid(owner) && valid(name))
    {
        return Ok(());
    }
    Err(FontFerryError::InvalidCatalog(
        "expected GitHub owner/repository".into(),
    ))
}

pub fn validate_public_https(url: &Url) -> Result<()> {
    if url.scheme() != "https" {
        return Err(FontFerryError::DownloadRejected(
            "only HTTPS URLs are allowed".into(),
        ));
    }
    if url.port() == Some(0) {
        return Err(FontFerryError::DownloadRejected(
            "invalid HTTPS port".into(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FontFerryError::DownloadRejected(
            "URL credentials are not allowed".into(),
        ));
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) if !public_address(IpAddr::V4(ip)) => {
            return Err(FontFerryError::DownloadRejected(
                "non-public address".into(),
            ));
        }
        Some(url::Host::Ipv6(ip)) if !public_address(IpAddr::V6(ip)) => {
            return Err(FontFerryError::DownloadRejected(
                "non-public address".into(),
            ));
        }
        Some(url::Host::Domain(host))
            if host.trim_end_matches('.').is_empty()
                || host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
                || host.trim_end_matches('.').ends_with(".localhost")
                || host.trim_end_matches('.').eq_ignore_ascii_case("local")
                || host.trim_end_matches('.').ends_with(".local") =>
        {
            return Err(FontFerryError::DownloadRejected("local hostname".into()));
        }
        None => return Err(FontFerryError::DownloadRejected("URL has no host".into())),
        _ => {}
    }
    Ok(())
}

pub fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 240
                // Conservatively exclude IETF protocol assignments, including anycast exceptions.
                || ip.octets()[..3] == [192, 0, 0]
                || ip.octets()[..3] == [192, 88, 99]
                || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
                || (ip.octets()[0] == 198 && (18..=19).contains(&ip.octets()[1])))
        }
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(
            || {
                !(ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.is_multicast()
                    || ip.segments()[0] & 0xe000 != 0x2000
                    || ip.segments()[0] == 0x2002 // 6to4
                    || (ip.segments()[0] == 0x2001 && (ip.segments()[1] < 0x200 || ip.segments()[1] == 0x0db8))
                    || (ip.segments()[0] == 0x3fff && ip.segments()[1] < 0x1000))
            },
            |ip| public_address(IpAddr::V4(ip)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_urls_are_checked_before_normalization() {
        for raw in [
            "https:///example.org",
            "https://example.org:0",
            "https://example.org:65536",
            "https://@example.org",
            "https://example.org/\n",
            "https://ex\tample.org",
            "https://example.org\\path",
            "https://a.localhost",
            "https://[::1]",
            "https://[2001:db8::1]",
            "https://[64:ff9b::1]",
            "file:///example",
            "http://example.org",
            "ftp://example.org",
            "data:,text",
            "javascript:",
        ] {
            assert!(parse_public_https(raw).is_err(), "{raw:?}");
        }
        for raw in [
            "https://github.com",
            "https://example.org:8443/a?b=1",
            "https://[2606:4700:4700::1111]",
        ] {
            assert!(parse_public_https(raw).is_ok(), "{raw:?}");
        }
    }
}
