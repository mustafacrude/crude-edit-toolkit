//! Reads the folder ID, and the resource key old links carry, out of a Google Drive link.

use tauri::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderLink {
    pub id: String,
    pub resource_key: Option<String>,
}

/// IDs and keys end up in search queries and request headers, so only the characters
/// Google uses are let through.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_id(s: &str) -> bool {
    s.len() >= 10 && is_token(s)
}

/// Whether a pasted link is Google Drive's, so it goes to the Drive screen.
pub fn is_drive_link(text: &str) -> bool {
    to_url(text).is_some_and(|u| u.host_str() == Some("drive.google.com"))
}

fn to_url(text: &str) -> Option<Url> {
    let text = text.trim();
    let full = if text.contains("://") {
        text.to_string()
    } else {
        format!("https://{text}")
    };
    Url::parse(&full)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

pub fn parse(text: &str) -> Result<FolderLink, String> {
    const NOT_DRIVE: &str =
        "That isn't a Google Drive link. Open the folder in Drive, choose Share, then Copy link.";
    const NO_FOLDER: &str = "That link doesn't point at a folder. Open the folder in Drive, choose Share, then Copy link.";
    const ONE_FILE: &str =
        "That's a link to a single file. Paste the link of the folder it's in instead.";

    let url = to_url(text).ok_or(NOT_DRIVE)?;
    match url.host_str() {
        Some("drive.google.com") => {}
        Some("docs.google.com") => return Err(ONE_FILE.into()),
        _ => return Err(NOT_DRIVE.into()),
    }
    let query = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.into_owned())
    };
    let parts: Vec<&str> = url
        .path_segments()
        .map(|p| p.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();

    // /drive/folders/ID, /drive/u/1/folders/ID, /drive/mobile/folders/ID
    let from_path = parts
        .iter()
        .position(|p| *p == "folders")
        .and_then(|i| parts.get(i + 1))
        .map(|s| s.to_string());
    if from_path.is_none() && parts.windows(2).any(|w| w == ["file", "d"]) {
        return Err(ONE_FILE.into());
    }
    // /open?id=ID, /folderview?id=ID, /a/company.com/folderview?id=ID
    let from_query = || {
        matches!(
            parts.last(),
            Some(&"open" | &"folderview" | &"embeddedfolderview")
        )
        .then(|| query("id"))
        .flatten()
    };
    let id = from_path
        .or_else(from_query)
        .filter(|id| is_id(id))
        .ok_or(NO_FOLDER)?;
    Ok(FolderLink {
        id,
        resource_key: query("resourcekey").filter(|k| is_token(k)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "1AbC-dEf_GhIjKlMnOpQrStUv";

    fn id_of(link: &str) -> String {
        parse(link).unwrap_or_else(|e| panic!("{link}: {e}")).id
    }

    #[test]
    fn folder_links() {
        for link in [
            format!("https://drive.google.com/drive/folders/{ID}"),
            format!("https://drive.google.com/drive/folders/{ID}?usp=sharing"),
            format!("https://drive.google.com/drive/folders/{ID}/"),
            format!("https://drive.google.com/drive/u/1/folders/{ID}?usp=drive_link"),
            format!("https://drive.google.com/drive/mobile/folders/{ID}"),
            format!("https://drive.google.com/open?id={ID}"),
            format!("https://drive.google.com/open?usp=sharing&id={ID}"),
            format!("https://drive.google.com/folderview?id={ID}#grid"),
            format!("https://drive.google.com/a/example.com/folderview?id={ID}"),
            format!("  drive.google.com/drive/folders/{ID}\n"),
        ] {
            assert_eq!(id_of(&link), ID, "{link}");
        }
        // A Shared Drive's own top folder.
        let shared = "0ALb3Xk9PqRsTUk9PVA";
        assert_eq!(
            id_of(&format!(
                "https://drive.google.com/drive/u/0/folders/{shared}"
            )),
            shared
        );
    }

    #[test]
    fn resource_keys() {
        let link = parse(&format!(
            "https://drive.google.com/drive/folders/{ID}?resourcekey=0-AbC_12&usp=sharing"
        ))
        .unwrap();
        assert_eq!(link.resource_key.as_deref(), Some("0-AbC_12"));
        let link = parse(&format!(
            "https://drive.google.com/open?id={ID}&resourceKey=0-x"
        ))
        .unwrap();
        assert_eq!(link.resource_key.as_deref(), Some("0-x"));
        // Something that isn't a key is dropped rather than sent on.
        let link = parse(&format!(
            "https://drive.google.com/drive/folders/{ID}?resourcekey=a%0Ab%2Cc"
        ))
        .unwrap();
        assert_eq!(link.resource_key, None);
    }

    #[test]
    fn refused_with_a_reason() {
        for (link, says) in [
            (
                format!("https://drive.google.com/file/d/{ID}/view"),
                "single file",
            ),
            (
                format!("https://docs.google.com/document/d/{ID}/edit"),
                "single file",
            ),
            (
                "https://drive.google.com/drive/my-drive".into(),
                "doesn't point at a folder",
            ),
            (
                "https://drive.google.com/drive/folders/".into(),
                "doesn't point at a folder",
            ),
            (
                "https://drive.google.com/drive/folders/a'b%20or%20c".into(),
                "doesn't point at a folder",
            ),
            (
                format!("https://drive.google.com.evil.test/drive/folders/{ID}"),
                "isn't a Google Drive link",
            ),
            (
                format!("https://evil.test/?u=drive.google.com/drive/folders/{ID}"),
                "isn't a Google Drive link",
            ),
            (
                format!("ftp://drive.google.com/drive/folders/{ID}"),
                "isn't a Google Drive link",
            ),
            ("".into(), "isn't a Google Drive link"),
        ] {
            let error = parse(&link).expect_err(&link);
            assert!(error.contains(says), "{link}: {error}");
        }
    }

    #[test]
    fn knows_a_drive_link() {
        assert!(is_drive_link("https://drive.google.com/file/d/x/view"));
        assert!(!is_drive_link(
            "https://youtube.com/watch?v=drive.google.com"
        ));
    }
}
