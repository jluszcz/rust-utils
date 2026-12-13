//! Secrets from SSM Parameter Store, as provisioned by the `lambda-utils`
//! Terraform module's `secrets` input.

use anyhow::{Context, Result, bail};
use aws_config::SdkConfig;
use aws_sdk_ssm::Client;

/// Suffix of the environment variable that names a secret's parameter.
///
/// `lambda-utils` sets `<SECRET>_PARAMETER=/<function>/<SECRET>` for each name
/// in its `secrets` input.
pub const PARAMETER_SUFFIX: &str = "_PARAMETER";

/// Prefix of the placeholder `lambda-utils` writes when it creates a parameter.
///
/// A value starting with it was never set, or was reset by the parameter being
/// recreated. Must match the module's `value_wo`. The colon is part of it so a
/// real secret that merely begins with "UNSET" is not refused.
pub const UNSET_PREFIX: &str = "UNSET:";

/// Where a secret comes from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    Value(String),
    Parameter(String),
}

fn source(var: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<Source> {
    if let Some(value) = lookup(var) {
        return Ok(Source::Value(value));
    }

    let parameter_var = format!("{var}{PARAMETER_SUFFIX}");
    match lookup(&parameter_var) {
        Some(parameter) => Ok(Source::Parameter(parameter)),
        None => bail!("Neither {var} nor {parameter_var} is set"),
    }
}

fn check_set(parameter: &str, value: String) -> Result<String> {
    if value.starts_with(UNSET_PREFIX) {
        bail!(
            "SSM parameter {parameter} still holds its placeholder; set it with \
             `aws ssm put-parameter --overwrite --name {parameter} --value ...`"
        );
    }
    Ok(value)
}

/// Reads the secret `var`.
///
/// Returns the environment variable `var` itself when it is set, which is how
/// a local run supplies the secret. Otherwise reads and decrypts the SSM
/// parameter named by `<var>_PARAMETER`, which is how a Lambda provisioned by
/// `lambda-utils` gets it, so the value appears in neither the function's
/// configuration nor Terraform state.
///
/// Each call is a network round trip. A Lambda that serves more than one
/// invocation per container should read secrets once, at cold start.
///
/// # Errors
///
/// Returns an error if neither variable is set, the parameter cannot be read,
/// or it still holds the placeholder `lambda-utils` wrote at creation.
pub async fn secret(var: &str) -> Result<String> {
    match source(var, |v| std::env::var(v).ok())? {
        Source::Value(value) => Ok(value),
        Source::Parameter(parameter) => {
            let value = parameter_value(&crate::aws::config(None).await, &parameter).await?;
            check_set(&parameter, value)
        }
    }
}

/// Reads SSM parameter `name`, decrypting it if it is a `SecureString`.
pub(crate) async fn parameter_value(config: &SdkConfig, name: &str) -> Result<String> {
    Client::new(config)
        .get_parameter()
        .name(name)
        .with_decryption(true)
        .send()
        .await
        .with_context(|| format!("Failed to read SSM parameter {name}"))?
        .parameter
        .and_then(|p| p.value)
        .with_context(|| format!("SSM parameter {name} has no value"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| vars.get(k).cloned()
    }

    #[test]
    fn test_plain_variable_is_used_directly() {
        let source = source("KEY", lookup(&[("KEY", "secret")])).unwrap();

        assert_eq!(source, Source::Value("secret".to_string()));
    }

    #[test]
    fn test_plain_variable_wins_over_parameter() {
        let source = source(
            "KEY",
            lookup(&[("KEY", "secret"), ("KEY_PARAMETER", "/app/KEY")]),
        )
        .unwrap();

        assert_eq!(source, Source::Value("secret".to_string()));
    }

    #[test]
    fn test_parameter_variable_names_the_parameter() {
        let source = source("KEY", lookup(&[("KEY_PARAMETER", "/app/KEY")])).unwrap();

        assert_eq!(source, Source::Parameter("/app/KEY".to_string()));
    }

    #[test]
    fn test_neither_variable_is_an_error_naming_both() {
        let err = source("KEY", lookup(&[])).unwrap_err().to_string();

        assert!(
            err.contains("KEY") && err.contains("KEY_PARAMETER"),
            "{err}"
        );
    }

    #[test]
    fn test_placeholder_is_refused() {
        let placeholder =
            "UNSET: aws ssm put-parameter --overwrite --name /app/KEY --value ...".to_string();

        let err = check_set("/app/KEY", placeholder).unwrap_err().to_string();

        assert!(err.contains("/app/KEY"), "{err}");
    }

    #[test]
    fn test_real_value_starting_with_unset_is_returned() {
        assert_eq!(
            check_set("/app/KEY", "UNSETx9q".to_string()).unwrap(),
            "UNSETx9q"
        );
    }

    #[test]
    fn test_real_value_is_returned() {
        assert_eq!(
            check_set("/app/KEY", "secret".to_string()).unwrap(),
            "secret"
        );
    }
}
