// Runs each tests/*.test file as a separate test case.
// Set UPDATE_TESTS=1 to overwrite expected outputs with the actual outputs instead.
// Set ONESUBML_CACHE_DIR to cache JS execution results.

use std::env;
use std::fmt;
use std::path::{Path, PathBuf};

use cli_lib::js_executor::JsExecutor;
use cli_lib::test_cases::{check_test, parse_test_file, update_test_file};

// datatest-stable reports errors with {:?}, so make Debug print the message unescaped.
struct Mismatch(String);
impl fmt::Debug for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Mismatch {}

fn run(path: &Path, contents: String) -> datatest_stable::Result<()> {
    let js_executor = JsExecutor::new(env::var_os("ONESUBML_CACHE_DIR").filter(|d| !d.is_empty()).map(PathBuf::from));
    let test = parse_test_file(&contents);
    if env::var_os("UPDATE_TESTS").is_some() {
        update_test_file(path, &test, &js_executor);
        Ok(())
    } else {
        Ok(check_test(&test, &js_executor).map_err(Mismatch)?)
    }
}

datatest_stable::harness! {
    { test = run, root = "../tests", pattern = r"\.test$" },
}
