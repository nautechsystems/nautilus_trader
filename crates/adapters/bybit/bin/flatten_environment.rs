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

use std::env::{self, VarError};

use nautilus_bybit::common::enums::BybitEnvironment;

pub(super) fn load_environment() -> anyhow::Result<BybitEnvironment> {
    let read_environment = || {
        select_environment(
            env::var("BYBIT_DEMO").as_deref(),
            env::var("BYBIT_TESTNET").as_deref(),
        )
    };

    // dotenvy treats non-Unicode exported values as missing and can overwrite them
    read_environment()?;

    if let Err(e) = dotenvy::dotenv()
        && !e.not_found()
    {
        anyhow::bail!("Failed to load .env");
    }

    read_environment()
}

fn select_environment(
    demo: Result<&str, &VarError>,
    testnet: Result<&str, &VarError>,
) -> anyhow::Result<BybitEnvironment> {
    match (
        parse_selector("BYBIT_DEMO", demo)?,
        parse_selector("BYBIT_TESTNET", testnet)?,
    ) {
        (true, true) => anyhow::bail!("BYBIT_DEMO and BYBIT_TESTNET cannot both be true"),
        (true, false) => Ok(BybitEnvironment::Demo),
        (false, true) => Ok(BybitEnvironment::Testnet),
        (false, false) => Ok(BybitEnvironment::Mainnet),
    }
}

fn parse_selector(name: &str, value: Result<&str, &VarError>) -> anyhow::Result<bool> {
    match value {
        Ok("true") => Ok(true),
        Ok("false") | Err(VarError::NotPresent) => Ok(false),
        _ => anyhow::bail!("{name} must be true or false"),
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs, process::Command};

    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(None, None, BybitEnvironment::Mainnet)]
    #[case(Some("false"), Some("false"), BybitEnvironment::Mainnet)]
    #[case(Some("true"), None, BybitEnvironment::Demo)]
    #[case(Some("false"), Some("true"), BybitEnvironment::Testnet)]
    fn test_select_environment(
        #[case] demo: Option<&str>,
        #[case] testnet: Option<&str>,
        #[case] expected: BybitEnvironment,
    ) {
        let demo = demo.ok_or(&VarError::NotPresent);
        let testnet = testnet.ok_or(&VarError::NotPresent);

        assert_eq!(select_environment(demo, testnet).unwrap(), expected);
    }

    #[rstest]
    #[case(Ok("invalid".into()), Err(VarError::NotPresent), "BYBIT_DEMO must be true or false")]
    #[case(Ok("true".into()), Ok("1".into()), "BYBIT_TESTNET must be true or false")]
    #[case(Err(VarError::NotUnicode("invalid bytes".into())), Ok("true".into()), "BYBIT_DEMO must be true or false")]
    #[case(Ok("true".into()), Ok("true".into()), "BYBIT_DEMO and BYBIT_TESTNET cannot both be true")]
    fn test_select_environment_rejects_invalid_flags(
        #[case] demo: Result<String, VarError>,
        #[case] testnet: Result<String, VarError>,
        #[case] expected: &str,
    ) {
        assert_eq!(
            select_environment(demo.as_deref(), testnet.as_deref())
                .unwrap_err()
                .to_string(),
            expected
        );
    }

    #[rstest]
    #[case::valid_dotenv("BYBIT_TESTNET=true\n", None, "Testnet")]
    #[case::valid_export("BYBIT_TESTNET=false\n", Some("true"), "Testnet")]
    #[case::malformed_dotenv("BYBIT_TESTNET=\"true\n", None, "Failed to load .env")]
    fn test_load_environment(
        #[case] dotenv: &str,
        #[case] exported: Option<&str>,
        #[case] expected: &str,
    ) {
        assert_loaded_environment(dotenv, exported.map(OsStr::new), expected);
    }

    #[cfg(unix)]
    #[rstest]
    fn test_load_environment_rejects_non_unicode_export_before_dotenv() {
        use std::os::unix::ffi::OsStrExt;

        assert_loaded_environment(
            "BYBIT_TESTNET=false\n",
            Some(OsStr::from_bytes(&[0xff])),
            "BYBIT_TESTNET must be true or false",
        );
    }

    fn assert_loaded_environment(dotenv: &str, exported: Option<&OsStr>, expected: &str) {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join(".env"), dotenv).unwrap();

        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "flatten_environment::tests::test_load_environment_in_child",
                "--ignored",
                "--nocapture",
            ])
            .current_dir(directory.path())
            .env_remove("BYBIT_DEMO")
            .env_remove("BYBIT_TESTNET");

        if let Some(value) = exported {
            child.env("BYBIT_TESTNET", value);
        }

        let output = child.output().unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let actual = stdout
            .lines()
            .find_map(|line| line.strip_prefix("Selected environment: "));

        assert_eq!(output.status.code(), Some(0));
        assert_eq!(actual, Some(expected));
    }

    #[rstest]
    #[ignore = "runs only in an isolated child process"]
    fn test_load_environment_in_child() {
        let selection = match load_environment() {
            Ok(environment) => format!("{environment:?}"),
            Err(e) => e.to_string(),
        };

        println!("\nSelected environment: {selection}");
    }
}
