use super::*;
use crate::secrets::SecretString;
use crate::template::Rendered;

fn rendered(s: &str) -> Rendered {
    Rendered::literal(s)
}

fn secret(s: &str) -> SecretString {
    SecretString::new(Rendered::literal(s))
}

fn secret_empty() -> SecretString {
    SecretString::new(Rendered::EMPTY)
}

#[test]
fn credential_gap_both_present_is_none() {
    let user = rendered("alice");
    let pass = secret("s3cret");
    // `None` lets `setup_mqtt` call `set_credentials` verbatim.
    assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
}

#[test]
fn credential_gap_neither_present_is_none() {
    // `None` lets `setup_mqtt` proceed without credentials.
    assert_eq!(credential_gap(None, None), None);
}

#[test]
fn credential_gap_username_only_names_missing_password() {
    let user = rendered("alice");
    let gap = credential_gap(Some(&user), None).expect("lone username is a gap");
    assert_eq!(
        gap,
        "mqtt username is set but no password was given; set a password or remove the username"
    );
    assert!(!gap.contains("alice"), "error must not leak the username");
}

#[test]
fn credential_gap_password_only_names_missing_username() {
    let pass = secret("s3cret");
    let gap = credential_gap(None, Some(&pass)).expect("lone password is a gap");
    assert_eq!(
        gap,
        "mqtt password is set but no username was given; set a username or remove the password"
    );
    assert!(!gap.contains("s3cret"), "error must not leak the password");
}

#[test]
fn credential_gap_both_present_with_empty_username_is_none() {
    let user = Rendered::EMPTY;
    let pass = secret("s3cret");
    // Empty strings count as present: `set_credentials` is taken.
    assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
}

#[test]
fn credential_gap_both_present_with_empty_password_is_none() {
    let user = rendered("alice");
    let pass = secret_empty();
    // Empty strings count as present: `set_credentials` is taken.
    assert_eq!(credential_gap(Some(&user), Some(&pass)), None);
}

#[test]
fn credential_gap_both_present_with_both_empty_is_none() {
    // Empty strings count as present: `set_credentials` is taken.
    assert_eq!(
        credential_gap(Some(&Rendered::EMPTY), Some(&secret_empty())),
        None
    );
}

#[test]
fn credential_gap_lone_empty_username_is_still_a_gap() {
    assert!(credential_gap(Some(&Rendered::EMPTY), None).is_some());
}

#[test]
fn credential_gap_lone_empty_password_is_still_a_gap() {
    assert!(credential_gap(None, Some(&secret_empty())).is_some());
}
