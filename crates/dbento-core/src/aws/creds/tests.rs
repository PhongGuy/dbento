use super::AwsCredentials;
use crate::secrets::Secret;

#[test]
fn credentials_never_print_their_secrets() {
    let creds = AwsCredentials {
        access_key_id: "AKIDENV".to_owned(),
        secret_access_key: Secret::new("envsecret"),
        session_token: Some(Secret::new("sessiontoken")),
    };
    let shown = format!("{creds:?}");
    assert!(
        shown.contains("AKIDENV")
            && !shown.contains("envsecret")
            && !shown.contains("sessiontoken"),
        "{shown}"
    );
}
