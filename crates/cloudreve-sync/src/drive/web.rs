use super::config::DriveConfig;
use anyhow::{Result, ensure};
use url::Url;

/// Open a folder, optionally selecting a file, using the browser's own session.
pub fn view_online_url(
    folder_path: &str,
    open_file: Option<&str>,
    config: &DriveConfig,
) -> Result<String> {
    let mut base = config.instance_url.parse::<Url>()?;
    ensure!(
        matches!(base.scheme(), "http" | "https")
            && base.host_str().is_some()
            && base.username().is_empty()
            && base.password().is_none(),
        "The site must be an HTTP(S) URL without embedded credentials"
    );
    base.set_path("/home");
    base.set_query(None);
    base.set_fragment(None);
    {
        let mut query = base.query_pairs_mut();
        query.append_pair("path", folder_path);
        if let Some(file) = open_file {
            query.append_pair("open", file);
        }
        query.append_pair("user_hint", &config.user_id);
    }
    Ok(base.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_links_preserve_encoded_paths_without_inheriting_site_query_or_credentials() {
        let config = DriveConfig {
            instance_url: "https://example.test/old?temporary=private#fragment".into(),
            user_id: "account".into(),
            ..Default::default()
        };
        let folder = "cloudreve://my/%E6%96%87%E4%BB%B6/%23%25";
        let file = format!("{folder}/a%3Fb.txt");
        let url = Url::parse(&view_online_url(folder, Some(&file), &config).unwrap()).unwrap();
        assert_eq!(url.path(), "/home");
        assert_eq!(url.fragment(), None);
        assert_eq!(
            url.query_pairs().collect::<Vec<_>>(),
            [
                ("path".into(), folder.into()),
                ("open".into(), file.into()),
                ("user_hint".into(), "account".into())
            ]
        );
        for site in [
            "file:///tmp/test",
            "javascript:alert(1)",
            "https://user:password@example.test",
        ] {
            let config = DriveConfig {
                instance_url: site.into(),
                ..Default::default()
            };
            assert!(view_online_url(folder, None, &config).is_err());
        }
    }
}
