// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

//! Process tests for the `lighter-integrator-revoke` command.
//!
//! The command always targets a real venue host, so each child process gets a loopback proxy that
//! records connections and never forwards them. [`RecordingProxy::start`] first proves in a separate
//! process that the HTTP client uses this proxy, and fails the test before the command starts if not.

use std::{
    env,
    io::{BufRead, BufReader, ErrorKind, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    process::{Child, Command, Output, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::Duration,
};
#[cfg(unix)]
use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

use nautilus_lighter::{
    common::enums::LighterEnvironment,
    http::{client::LighterRawHttpClient, query::LighterOrderBookDetailsQuery},
};
use rstest::rstest;

const CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);
const MAINNET_CONNECT: &str = "CONNECT mainnet.zklighter.elliot.ai:443 HTTP/1.1";
const TESTNET_CONNECT: &str = "CONNECT api.testnet.lighter.xyz:443 HTTP/1.1";

// Loopback target, so the check never leaves the host
const PROXY_CHECK_URL: &str = "https://127.0.0.1:1";
const PROXY_CHECK_CONNECT: &str = "CONNECT 127.0.0.1:1 HTTP/1.1";
const PROXY_CHECK_MARKER: &str = "PROXY_CHECK_CHILD";

// With an ECDSA key the command looks up the key before it signs; a Schnorr key has no lookup
const ECDSA_KEY: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const CREDENTIALS: [(&str, &str); 6] = [
    ("LIGHTER_API_KEY_INDEX", "5"),
    ("LIGHTER_API_SECRET", ECDSA_KEY),
    ("LIGHTER_ACCOUNT_INDEX", "123456"),
    ("LIGHTER_TESTNET_API_KEY_INDEX", "6"),
    ("LIGHTER_TESTNET_API_SECRET", ECDSA_KEY),
    ("LIGHTER_TESTNET_ACCOUNT_INDEX", "654321"),
];

#[rstest]
#[case::default(&[], "\n", MAINNET_CONNECT)]
#[case::mainnet(&["mainnet"], "\n", MAINNET_CONNECT)]
#[case::testnet(&["testnet"], "\n", TESTNET_CONNECT)]
#[case::windows_line_ending(&[], "\r\n", MAINNET_CONNECT)]
fn test_confirmation_contacts_selected_network(
    #[case] args: &[&str],
    #[case] input: &str,
    #[case] expected: &str,
) {
    let proxy = RecordingProxy::start();
    let mut command = revoke_command(&proxy);
    command.args(args).envs(CREDENTIALS);

    let child = spawn(&mut command, input.as_bytes());
    let connection = proxy.first_connection(child);

    assert_eq!(connection, expected);
}

#[rstest]
#[case::end_of_input(b"")]
#[case::invalid_utf8(b"\xff\n")]
#[case::yes(b"yes\n")]
#[case::space(b" \n")]
#[case::carriage_return(b"\r")]
fn test_refusal_makes_no_connection(#[case] input: &[u8]) {
    let proxy = RecordingProxy::start();
    let mut command = revoke_command(&proxy);
    command.envs(CREDENTIALS);

    let output = run(&mut command, input);
    let connections = proxy.connections();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(connections, Vec::<String>::new());
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: Revocation not confirmed, nothing was sent to Lighter"),
        "{stderr}"
    );
}

#[rstest]
#[case::mistyped(&["tesnet"], "Unknown environment 'tesnet'")]
#[case::letter_case(&["Testnet"], "Unknown environment 'Testnet'")]
#[case::empty(&[""], "Unknown environment ''")]
#[case::extra(&["testnet", "mainnet"], "Unexpected argument 'mainnet'")]
fn test_invalid_arguments_make_no_connection(
    #[case] args: &[&str],
    #[case] expected: &str,
    #[values(true, false)] with_credentials: bool,
) {
    let proxy = RecordingProxy::start();
    let mut command = revoke_command(&proxy);
    command.args(args);

    if with_credentials {
        command.envs(CREDENTIALS);
    }

    let output = run(&mut command, b"\n");
    let connections = proxy.connections();

    assert_eq!(connections, Vec::<String>::new());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("Error: {expected}, expected at most one of 'mainnet' (default) or 'testnet'\n"),
    );
}

#[cfg(unix)]
#[rstest]
fn test_non_unicode_argument_makes_no_connection() {
    let proxy = RecordingProxy::start();
    let mut command = revoke_command(&proxy);
    command.arg(OsStr::from_bytes(b"\xff")).envs(CREDENTIALS);

    let output = run(&mut command, b"\n");
    let connections = proxy.connections();

    assert_eq!(connections, Vec::<String>::new());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Error: Unknown environment '\u{fffd}', expected at most one of 'mainnet' (default) or 'testnet'\n",
    );
}

#[ignore = "runs only in the child process of the proxy check"]
#[tokio::test]
async fn proxy_check_child() {
    if env::var_os(PROXY_CHECK_MARKER).is_none() {
        return;
    }

    let client = LighterRawHttpClient::new(
        LighterEnvironment::Mainnet,
        Some(PROXY_CHECK_URL.to_string()),
        5,
        None,
    )
    .unwrap();
    client
        .get_order_book_details(&LighterOrderBookDetailsQuery::default())
        .await
        .unwrap();
}

struct RecordingProxy {
    address: SocketAddr,
    request_lines: Receiver<String>,
}

impl RecordingProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, request_lines) = channel();

        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut line = String::new();
                // A connection counts even when it breaks before the request line
                let _ = BufReader::new(stream.unwrap()).read_line(&mut line);

                if sender.send(line.trim_end().to_string()).is_err() {
                    break;
                }
            }
        });

        let proxy = Self {
            address,
            request_lines,
        };

        proxy.check_client_uses_proxy();
        proxy
    }

    fn check_client_uses_proxy(&self) {
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "integrator_revoke::proxy_check_child",
                "--ignored",
            ])
            .env(PROXY_CHECK_MARKER, "1");
        self.set_environment(&mut command);

        let child = spawn(&mut command, b"");
        assert_eq!(self.first_connection(child), PROXY_CHECK_CONNECT);

        // Discard any retry that the check made before it stopped
        self.connections();
    }

    // Removes inherited Lighter and proxy settings, then routes the process to this proxy
    fn set_environment(&self, command: &mut Command) {
        for (name, _) in env::vars_os() {
            let upper = name.to_string_lossy().to_uppercase();
            if upper.starts_with("LIGHTER_") || upper.ends_with("_PROXY") {
                command.env_remove(name);
            }
        }

        command
            .env_remove("REQUEST_METHOD")
            .env("HTTPS_PROXY", format!("http://{}", self.address));
    }

    // Stops the process at its first connection, which skips the retries of the HTTP client
    fn first_connection(&self, mut child: Child) -> String {
        let connection = self.request_lines.recv_timeout(CONNECTION_TIMEOUT);
        child.kill().unwrap();
        child.wait().unwrap();
        connection.expect("the process should connect to the proxy")
    }

    // Returns the unread connections of processes that have exited
    fn connections(&self) -> Vec<String> {
        const END: &str = "END";

        writeln!(TcpStream::connect(self.address).unwrap(), "{END}").unwrap();
        self.request_lines
            .iter()
            .take_while(|line| line != END)
            .collect()
    }
}

fn revoke_command(proxy: &RecordingProxy) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_lighter-integrator-revoke"));
    proxy.set_environment(&mut command);
    command
        // A backtrace would follow the error on stderr
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .env("NAUTILUS_LOG", "stdout=Off;fileout=Off")
        .env("TOKIO_WORKER_THREADS", "1");
    command
}

fn run(command: &mut Command, input: &[u8]) -> Output {
    spawn(command, input).wait_with_output().unwrap()
}

fn spawn(command: &mut Command, input: &[u8]) -> Child {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The process can exit before it reads its input
    if let Err(e) = child.stdin.take().unwrap().write_all(input) {
        assert_eq!(e.kind(), ErrorKind::BrokenPipe);
    }

    child
}
