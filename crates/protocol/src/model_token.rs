//! Model selection shared by the CLI and child sessions.

/// A token either identifies one configured route or needs user correction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelTokenError {
    Unknown { token: String },
    Ambiguous { token: String, choices: Vec<String> },
}

/// Resolve a provider-qualified token or a unique bare ID. A known provider
/// reserves its prefix even when it currently exposes no matching model.
pub fn resolve_model_identity<'a, T>(
    token: &str,
    mut providers: impl Iterator<Item = &'a str>,
    mut routes: impl Iterator<Item = (&'a str, &'a str, T)>,
) -> Result<T, ModelTokenError> {
    let unknown = || ModelTokenError::Unknown {
        token: token.to_owned(),
    };
    if let Some((provider, id)) = token.split_once('/') {
        if providers.any(|name| name == provider && !name.is_empty()) {
            return routes
                .find(|(name, model, _)| *name == provider && *model == id)
                .map(|(_, _, route)| route)
                .ok_or_else(unknown);
        }
    }
    let mut matches = routes.filter(|(_, model, _)| *model == token);
    let (first, _, route) = matches.next().ok_or_else(unknown)?;
    let Some((second, _, _)) = matches.next() else {
        return Ok(route);
    };
    let choices = [first, second]
        .into_iter()
        .chain(matches.map(|(name, _, _)| name))
        .map(|name| format!("{name}/{token}"))
        .collect();
    Err(ModelTokenError::Ambiguous {
        token: token.to_owned(),
        choices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_prefix_precedes_a_slash_in_a_model_id() {
        let resolve = |providers: &[&str], token: &str| {
            resolve_model_identity(
                token,
                providers.iter().copied(),
                [
                    ("local", "org/model", 1),
                    ("org", "model", 2),
                    ("other", "model", 3),
                    ("local", "empty/m", 4),
                ]
                .into_iter(),
            )
        };
        assert_eq!(resolve(&["local"], "org/model"), Ok(1));
        assert_eq!(resolve(&["local", "org"], "org/model"), Ok(2));
        assert_eq!(resolve(&["local", "org"], "local/org/model"), Ok(1));
        assert!(matches!(
            resolve(&["local", "empty"], "empty/m"),
            Err(ModelTokenError::Unknown { .. })
        ));
        assert!(matches!(
            resolve(&["local", "org", "other"], "model"),
            Err(ModelTokenError::Ambiguous { .. })
        ));
    }
}
