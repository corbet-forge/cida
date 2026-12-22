//! The spellings of the work contract: who (`<login>@<forge host>`) and which repository
//! (`<forge host>/<org>/<repo>`). Writers refuse any other spelling; readers take older lines as
//! they are and guess nothing.

/// A person, or a program under the login it runs for: `<login>@<forge host>` in lower case, a
/// bot's login ending in `[bot]`.
pub fn check_person(person: &str) -> Result<(), String> {
    let spelled = person.split_once('@').is_some_and(|(login, host)| {
        word(login.strip_suffix("[bot]").unwrap_or(login)) && host_name(host)
    });
    if spelled {
        Ok(())
    } else {
        Err(format!(
            "'{person}' is not spelled <login>@<forge host> in lower case"
        ))
    }
}

/// `repo` as a record carries it. The short `<org>/<repo>` is completed from the address of the
/// forge, where one is set and names a host.
pub fn full_repo(repo: &str, forge_url: Option<&str>) -> Result<String, String> {
    let parts: Vec<&str> = repo.split('/').collect();
    match parts.as_slice() {
        [host, org, name]
            if host_name(host)
                && (host.contains(['.', ':']) || *host == "localhost")
                && segment(org)
                && segment(name) =>
        {
            Ok(repo.to_string())
        }
        [org, name] if segment(org) && segment(name) => forge_url
            .and_then(forge_host)
            .map(|host| format!("{host}/{repo}"))
            .ok_or_else(|| {
                format!(
                    "'{repo}' names no forge: give <forge host>/<org>/<repo>, or set \
                     CIDA_FORGE_URL to the forge's http address"
                )
            }),
        _ => Err(format!("'{repo}' is not <forge host>/<org>/<repo>")),
    }
}

/// The host of an `http` or `https` address.
pub(crate) fn forge_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    Some(host.to_ascii_lowercase()).filter(|h| host_name(h))
}

fn word(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// A host in lower case, with or without a port.
fn host_name(s: &str) -> bool {
    let (host, port) = s.split_once(':').unwrap_or((s, "0"));
    word(host)
        && !host.contains('_')
        && !host.ends_with(['.', '-'])
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
}

/// An organisation or repository name as a forge takes it.
fn segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.ends_with(".git")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_is_a_login_at_a_forge() {
        for good in [
            "ada@git.example.org",
            "renovate[bot]@git.example.org",
            "a.b-c_d@localhost:3000",
        ] {
            assert_eq!(check_person(good), Ok(()), "{good}");
        }
        for bad in [
            "ada",
            "Ada@git.example.org",
            "ada@Git.example.org",
            "@git.example.org",
            "ada@",
            "ada@a@b",
            "ada @git.example.org",
            "[bot]@git.example.org",
        ] {
            assert!(check_person(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_repository_carries_its_forge() {
        let forge = Some("https://user@Git.Example.org:443/sub");
        assert_eq!(
            full_repo("Acme/widget", forge),
            Ok("git.example.org:443/Acme/widget".to_string())
        );
        assert_eq!(
            full_repo("git.example.org/acme/widget", None),
            Ok("git.example.org/acme/widget".to_string())
        );
        for url in [None, Some("/srv/forge"), Some("file:///srv/forge")] {
            assert!(full_repo("acme/widget", url).is_err(), "{url:?}");
        }
        for bad in [
            "widget",
            "a/b/c",
            "git.example.org/acme/widget.git",
            "git.example.org/../widget",
            "Git.example.org/acme/widget",
            "https://git.example.org/acme/widget",
            "acme/widget/",
        ] {
            assert!(full_repo(bad, forge).is_err(), "{bad}");
        }
    }
}
