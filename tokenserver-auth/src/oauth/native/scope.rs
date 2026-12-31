use reqwest::Url;

/// FxA requires every requested scope to be covered by at least one grant.
pub(super) fn scope_matches<'a>(
    provided: impl Iterator<Item = &'a str> + Clone,
    required: &[&str],
) -> bool {
    required.iter().all(|req| {
        provided.clone().any(|grant| {
            match (grant.starts_with("https:"), req.starts_with("https:")) {
                (true, true) => url_matches(grant, req),
                (false, false) => shortname_matches(grant, req),
                _ => false,
            }
        })
    })
}

fn url_matches(grant: &str, required: &str) -> bool {
    let (url, fragment) = grant.rsplit_once('#').unwrap_or((grant, ""));
    let (target, needed) = required.rsplit_once('#').unwrap_or((required, ""));
    if !fragment.is_empty() && fragment != needed {
        return false;
    }

    if !target
        .strip_prefix(url)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    {
        return false;
    }

    url.strip_prefix("https://")
        .is_some_and(|rest| !rest.starts_with(['/', '\\']))
        && Url::parse(url).is_ok_and(|parsed| parsed.has_host())
}

fn shortname_matches(grant: &str, required: &str) -> bool {
    let mut names: Vec<_> = grant.split(':').collect();
    let mut needed: Vec<_> = required.split(':').collect();
    if needed.last() == Some(&"write") {
        if names.last() != Some(&"write") {
            return false;
        }
        needed.pop();
    }
    if names.last() == Some(&"write") {
        names.pop();
    }
    needed.starts_with(&names)
}

#[cfg(test)]
mod tests {
    use super::super::SYNC_SCOPE;
    use super::*;

    #[test]
    fn pyfxa_scope_vectors() {
        // PyFxA TestScopeMatch vectors
        let sync = SYNC_SCOPE;
        let read = &format!("{sync}#read");
        let bookmarks = &format!("{sync}/bookmarks");
        let bookmarks_read = &format!("{bookmarks}#read");
        let cases: &[(&str, &str, bool)] = &[
            ("abc", "", true),
            ("", "abc", false),
            ("abc", "abc def", false),
            ("profile:write", "profile", true),
            ("profile", "profile:email", true),
            ("profile:write", "profile:email", true),
            ("profile:write", "profile:email:write", true),
            ("profile:email:write", "profile:email", true),
            ("profile profile:email:write", "profile:email", true),
            ("profile profile:email:write", "profile:display_name", true),
            (&format!("profile {sync}"), "profile", true),
            ("foo bar:baz", "foo:dee", true),
            ("foo bar:baz", "bar:baz", true),
            ("foo bar:baz", "foo:mah:pa bar:baz:quux", true),
            (&format!("profile {sync}"), sync, true),
            (sync, read, true),
            (sync, bookmarks, true),
            (sync, bookmarks_read, true),
            (read, bookmarks_read, true),
            (&format!("{read} profile"), bookmarks_read, true),
            ("profile:email:write", "profile", false),
            ("profile:email:write", "profile:write", false),
            ("profile:email", "profile:display_name", false),
            ("profilebogey", "profile", false),
            ("foo bar:baz", "bar", false),
            ("profile:write", sync, false),
            ("profile profile:email:write", "profile:write", false),
            ("https", sync, false),
            (sync, "profile", false),
            (read, bookmarks, false),
            (&format!("{sync}#write"), bookmarks_read, false),
            (bookmarks, sync, false),
            (bookmarks, &format!("{sync}/passwords"), false),
            (&format!("{sync}er"), sync, false),
            (sync, &format!("{sync}er"), false),
            ("https://identity.mozilla.org/apps/oldsync", sync, false),
            ("https://identity.mozilla.com", sync, true),
            ("https://identity.mozilla.com/apps/", sync, false),
            (&format!("{sync}#"), sync, true),
            (read, sync, false),
            ("https://[ https://identity.mozilla.com/apps", sync, true),
        ];
        for &(provided, required, expected) in cases {
            let scopes: Vec<_> = required.split_whitespace().collect();
            assert_eq!(
                scope_matches(provided.split_whitespace(), &scopes),
                expected,
                "provided {provided:?}, required {required:?}"
            );
        }
    }

    #[test]
    fn url_scopes_require_a_host() {
        for scope in [
            "https:",
            "https:/",
            "https://",
            "https:///apps",
            "https://[",
        ] {
            assert!(!scope_matches([scope].into_iter(), &[scope]));
            assert!(!scope_matches([scope].into_iter(), &[SYNC_SCOPE]));
            assert!(!scope_matches(
                [format!("{scope}#read").as_str()].into_iter(),
                &[&format!("{SYNC_SCOPE}#read")]
            ));
        }
    }
}
