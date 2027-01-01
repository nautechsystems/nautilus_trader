// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use std::{env, fmt::Debug, io::ErrorKind, net::TcpListener, process::Command};

use nautilus_network::websocket::TransportBackend;
use nautilus_okx::{
    common::enums::OKXEnvironment,
    http::client::{OKXHttpClient, OKXRawHttpClient},
    websocket::client::OKXWebSocketClient,
};
use rstest::rstest;

const ENV_CREDENTIALS: [&str; 3] = ["env-key", "env-secret", "env-passphrase"];
const EXPLICIT_CREDENTIALS: [&str; 3] = ["explicit-key", "explicit-secret", "explicit-passphrase"];
const EXPECTED_ERROR: &str = "NAUTILUS_OKX_TEST_EXPECTED_CREDENTIAL_ERROR";
const CHILD_ASSERTIONS_PASSED: &str = "OKX credential assertions passed";

#[rstest]
#[case::empty_key(0, "", "`api_key` must not be blank")]
#[case::whitespace_key(0, " \t", "`api_key` must not be blank")]
#[case::empty_secret(1, "", "`api_secret` must not be blank")]
#[case::whitespace_secret(1, "\u{2003}", "`api_secret` must not be blank")]
#[case::empty_passphrase(2, "", "`api_passphrase` must not be blank")]
#[case::whitespace_passphrase(2, " \t", "`api_passphrase` must not be blank")]
fn test_direct_constructors_reject_blank_before_connecting(
    #[case] index: usize,
    #[case] blank: &str,
    #[case] expected: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let mut credentials = EXPLICIT_CREDENTIALS;
    credentials[index] = blank;
    let [key, secret, passphrase] = credentials.map(str::to_owned);

    let http = OKXRawHttpClient::with_credentials(
        key.clone(),
        secret.clone(),
        passphrase.clone(),
        format!("http://{address}"),
        1,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    );

    let ws = OKXWebSocketClient::new(
        Some(format!("ws://{address}")),
        Some(key),
        Some(secret),
        Some(passphrase),
        None,
        None,
        None,
        TransportBackend::default(),
        None,
    );

    assert_credential_error(http, expected);
    assert_credential_error(ws, expected);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[rstest]
#[case::valid(None, None, "")]
#[case::empty_key(Some(0), Some(""), "`api_key` must not be blank")]
#[case::whitespace_key(Some(0), Some(" \t"), "`api_key` must not be blank")]
#[case::empty_secret(Some(1), Some(""), "`api_secret` must not be blank")]
#[case::whitespace_secret(Some(1), Some("\u{2003}"), "`api_secret` must not be blank")]
#[case::empty_passphrase(Some(2), Some(""), "`api_passphrase` must not be blank")]
#[case::whitespace_passphrase(Some(2), Some(" \t"), "`api_passphrase` must not be blank")]
#[case::missing_key(Some(0), None, "environment variable 'OKX_API_KEY' must be set")]
#[case::missing_secret(Some(1), None, "environment variable 'OKX_API_SECRET' must be set")]
#[case::missing_passphrase(Some(2), None, "environment variable 'OKX_API_PASSPHRASE' must be set")]
fn test_credential_environment_resolution(
    #[case] index: Option<usize>,
    #[case] value: Option<&str>,
    #[case] expected: &str,
) {
    let mut credentials = ENV_CREDENTIALS.map(Some);
    if let Some(index) = index {
        credentials[index] = value;
    }

    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "credential::test_credential_environment_child",
            "--ignored",
            "--nocapture",
        ])
        .env(EXPECTED_ERROR, expected);

    for (name, value) in ["OKX_API_KEY", "OKX_API_SECRET", "OKX_API_PASSPHRASE"]
        .into_iter()
        .zip(credentials)
    {
        if let Some(value) = value {
            command.env(name, value);
        } else {
            command.env_remove(name);
        }
    }

    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains(CHILD_ASSERTIONS_PASSED), "{stdout}");
}

#[rstest]
#[ignore = "run in an isolated process with synthetic credentials"]
fn test_credential_environment_child() {
    let Ok(expected) = env::var(EXPECTED_ERROR) else {
        return;
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();

    let (http, ws) = clients_with_credentials(&listener, [None; 3]);

    if expected.is_empty() {
        assert_eq!(http.unwrap().api_key(), Some(ENV_CREDENTIALS[0]));
        assert_eq!(ws.unwrap().api_key(), Some(ENV_CREDENTIALS[0]));

        for (index, field) in ["api_key", "api_secret", "api_passphrase"]
            .into_iter()
            .enumerate()
        {
            let mut credentials = EXPLICIT_CREDENTIALS.map(Some);
            credentials[index] = Some("");
            let (http, ws) = clients_with_credentials(&listener, credentials);
            let expected = format!("`{field}` must not be blank");
            assert_credential_error(http, &expected);
            assert_credential_error(ws, &expected);
        }
    } else {
        assert_credential_error(http, &expected);
        assert_credential_error(ws, &expected);
    }

    let (http, ws) = clients_with_credentials(&listener, EXPLICIT_CREDENTIALS.map(Some));
    assert_eq!(http.unwrap().api_key(), Some(EXPLICIT_CREDENTIALS[0]));
    assert_eq!(ws.unwrap().api_key(), Some(EXPLICIT_CREDENTIALS[0]));
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    println!("{CHILD_ASSERTIONS_PASSED}");
}

fn clients_with_credentials(
    listener: &TcpListener,
    credentials: [Option<&str>; 3],
) -> (
    anyhow::Result<OKXHttpClient>,
    anyhow::Result<OKXWebSocketClient>,
) {
    let address = listener.local_addr().unwrap();
    let [key, secret, passphrase] = credentials.map(|value| value.map(str::to_owned));
    let http = OKXHttpClient::with_credentials(
        key.clone(),
        secret.clone(),
        passphrase.clone(),
        Some(format!("http://{address}")),
        1,
        0,
        1,
        1,
        OKXEnvironment::Live,
        None,
    );
    let ws = OKXWebSocketClient::with_credentials(
        Some(format!("ws://{address}")),
        key,
        secret,
        passphrase,
        None,
        None,
        None,
        TransportBackend::default(),
        None,
    );

    (http, ws)
}

fn assert_credential_error(result: anyhow::Result<impl Debug>, expected: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), expected);

    let debug = format!("{error:?}");

    for value in ENV_CREDENTIALS.into_iter().chain(EXPLICIT_CREDENTIALS) {
        assert!(!debug.contains(value));
    }
}
