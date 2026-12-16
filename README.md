# Datadog Test Optimization for Rust

> [!NOTE]
> This library is in Preview. Features, settings, and behavior may change before general availability. To report a problem or give feedback, [open an issue](https://github.com/DataDog/dd-test-rs/issues/new/choose).

`dd-test-wrapper` instruments your Rust tests and reports them to [Datadog Test Optimization](https://docs.datadoghq.com/tests/). It works as a `RUSTC_WORKSPACE_WRAPPER`, so `cargo test` and `cargo nextest run` report results without changes to your tests or your `Cargo.toml`.

## Features

- [Test Optimization](https://docs.datadoghq.com/tests/): results, durations, and errors of every test, with CI and git metadata.
- [Flaky Test Management](https://docs.datadoghq.com/tests/flaky_management/): quarantine, disable, or attempt to fix flaky tests from Datadog.
- [Auto Test Retries](https://docs.datadoghq.com/tests/flaky_tests/auto_test_retries/): retry failed tests, so a test that passes on retry does not fail your build.
- [Early Flake Detection](https://docs.datadoghq.com/tests/flaky_tests/early_flake_detection/): run new tests several times to detect flakiness before they reach your default branch.

Features are turned on and off in the Test Optimization settings of your repository in Datadog.

## Requirements

- Projects built with Cargo, using the standard test harness.
- Rust 1.81 or later to build and run tests, on Linux or macOS.
- A Datadog [API key](https://docs.datadoghq.com/account_management/api-app-keys/). Results go directly to Datadog, so the Datadog Agent is not needed.

## Installation

Install the latest release, or a specific one, with `install.sh`. It downloads the archive for your platform, checks it against the release's `SHA256SUMS`, and installs `dd-test-wrapper` in `~/.local/bin`. Pass `--dir` to install it in another directory:

```bash
curl -fsSL https://github.com/DataDog/dd-test-rs/releases/latest/download/install.sh | bash
curl -fsSL https://github.com/DataDog/dd-test-rs/releases/latest/download/install.sh | bash -s -- --version vX.Y.Z
```

[GitHub releases](https://github.com/DataDog/dd-test-rs/releases) also provide platform archives and a `SHA256SUMS` file for manual installation. Each archive contains `dd-test-wrapper` and its licenses:

| Platform | Archive |
| --- | --- |
| Linux x86-64 | `dd-test-wrapper-linux-amd64.tar.gz` |
| Linux ARM64 | `dd-test-wrapper-linux-arm64.tar.gz` |
| macOS x86-64 | `dd-test-wrapper-darwin-amd64.tar.gz` |
| macOS ARM64 | `dd-test-wrapper-darwin-arm64.tar.gz` |

The Linux binaries are statically linked. For example, on Linux x86-64:

```bash
mkdir -p "$HOME/.local/bin"
curl -fsSL https://github.com/DataDog/dd-test-rs/releases/latest/download/dd-test-wrapper-linux-amd64.tar.gz | tar -xz -C "$HOME/.local/bin" dd-test-wrapper
"$HOME/.local/bin/dd-test-wrapper" --version
```

## Setup

Set these environment variables, then run your tests as usual. CI and git metadata are detected automatically across major CI providers.

```bash
export RUSTC_WORKSPACE_WRAPPER="$HOME/.local/bin/dd-test-wrapper"
export DD_API_KEY="your-api-key"
export DD_SITE="datadoghq.com"  # optional, default datadoghq.com
export DD_SERVICE="my-crate"    # optional, defaults to repository name
export DD_ENV="ci"              # optional
cargo test
```

`cargo nextest run` works too. See [cargo nextest](#cargo-nextest).

- `RUSTC_WORKSPACE_WRAPPER` accepts the name of a binary on your `PATH` or a full path. `DD_SITE` is the [Datadog site](https://docs.datadoghq.com/getting_started/site/) of your organization.
- When `DD_API_KEY` is missing, or Datadog cannot be reached, tests run normally and a warning is printed.
- The first build with the wrapper recompiles your workspace crates, because Cargo includes the wrapper in its build fingerprint. Dependencies stay cached.
- When a feature changes the outcome of a test, such as a failed test that passes on retry, the test binary prints a summary line such as `Datadog Test Optimization: 2 retried executions, 1 quarantined failures ignored`.

## Auto-instrumentation

CI auto-instrumentation installs `dd-test-wrapper` and sets the environment for you. In GitHub Actions, run the action after checkout and your Rust setup step. Organizations not on US1 pass `site`, such as `datadoghq.eu`:

```yaml
- uses: datadog/test-visibility-github-action@v3
  with:
    languages: rust
    api_key: ${{ secrets.DD_API_KEY }}
- run: cargo test
```

- **GitHub Actions**: [`DataDog/test-visibility-github-action`](https://github.com/DataDog/test-visibility-github-action), with `languages: rust`.
- **Install script**, for other CI providers or local runs: [`DataDog/test-visibility-install-script`](https://github.com/DataDog/test-visibility-install-script), with `DD_CIVISIBILITY_INSTRUMENTATION_LANGUAGES=rust`. It prints the environment variables to export.
- **GitLab CI**: [`DataDog/test-optimization-gitlab-script`](https://github.com/DataDog/test-optimization-gitlab-script), with `LANGUAGES="rust"`.
- **CircleCI**: [`DataDog/test-optimization-circleci-orb`](https://github.com/DataDog/test-optimization-circleci-orb), with `languages: rust`. See the [CircleCI Orb Registry](https://circleci.com/orbs/registry/orb/datadog/test-optimization-circleci-orb).

## Configuration

All settings are environment variables. Boolean values accept `true`, `false`, `1`, and `0`.

### Main settings

| Variable | Default | Description |
| --- | --- | --- |
| `DD_API_KEY` | none | Your Datadog API key. Required to report results, unless `DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES` is `true`. |
| `DD_SITE` | `datadoghq.com` | Your Datadog site. |
| `DD_SERVICE` | repository name, or the test module when there is no repository URL | The service your tests belong to. |
| `DD_ENV` | `none` | The environment, such as `ci` or `local`. |
| `DD_TEST_SESSION_NAME` | CI job name and test command, or the test command | A name that groups test sessions in Datadog. Under `bazel test`, the Bazel target is used when this is not set. |
| `DD_TAGS` | none | Custom tags for every test event, as `key:value` pairs separated by commas or by spaces (do not mix delimiters). Tags named `test.configuration.<name>` also add test configuration. |
| `DD_CIVISIBILITY_ENABLED` | `true` | Set to `false` to run tests without reporting to Datadog. |
| `DD_TRACE_DEBUG` | `false` | Print debug logs. |

### Feature settings

These settings only override or turn off features enabled in Datadog.

| Variable | Default | Description |
| --- | --- | --- |
| `DD_CIVISIBILITY_FLAKY_RETRY_ENABLED` | `true` | Auto Test Retries. |
| `DD_CIVISIBILITY_FLAKY_RETRY_COUNT` | `5` | Additional retries for each failed test. |
| `DD_CIVISIBILITY_TOTAL_FLAKY_RETRY_COUNT` | `1000` | Maximum failed tests retried by Auto Test Retries in one test binary process. |
| `DD_CIVISIBILITY_EARLY_FLAKE_DETECTION_ENABLED` | `true` | Early Flake Detection. |
| `DD_TEST_MANAGEMENT_ENABLED` | `true` | Flaky Test Management. |
| `DD_TEST_MANAGEMENT_ATTEMPT_TO_FIX_RETRIES` | Datadog setting, or `20` | Maximum retries after the first execution of an attempt-to-fix test (positive integer; stops on first failure). |

### Git metadata

Git metadata is detected from your CI provider and your local checkout. These variables override detected values, or supply them when neither is available, such as in a container without `.git`.

| Variable | Description |
| --- | --- |
| `DD_GIT_REPOSITORY_URL` | Repository URL. |
| `DD_GIT_COMMIT_SHA` | Full commit SHA. |
| `DD_GIT_BRANCH` | Branch name. |
| `DD_GIT_TAG` | Tag name, for tag builds. |
| `DD_GIT_COMMIT_MESSAGE` | Commit message. |
| `DD_GIT_COMMIT_AUTHOR_NAME`, `DD_GIT_COMMIT_AUTHOR_EMAIL`, `DD_GIT_COMMIT_AUTHOR_DATE` | Commit author. |
| `DD_GIT_COMMIT_COMMITTER_NAME`, `DD_GIT_COMMIT_COMMITTER_EMAIL`, `DD_GIT_COMMIT_COMMITTER_DATE` | Commit committer. |
| `DD_GIT_PULL_REQUEST_BASE_BRANCH`, `DD_GIT_PULL_REQUEST_BASE_BRANCH_SHA` | Pull request base branch and its SHA. |
| `DD_GIT_COMMIT_HEAD_SHA` | Pull request head commit SHA. |

### Advanced

| Variable | Default | Description |
| --- | --- | --- |
| `DD_INSTRUMENTATION_TELEMETRY_ENABLED` | `true` | Send telemetry about the library itself, independent of the Test Optimization settings of your repository. |
| `DD_CIVISIBILITY_AGENTLESS_URL` | derived from `DD_SITE` | Base URL for Datadog requests, such as a proxy. |
| `DD_INSTRUMENTATION_TELEMETRY_URL` | `DD_CIVISIBILITY_AGENTLESS_URL`, or derived from `DD_SITE` | Override the telemetry URL. |
| `DD_TEST_AGENT` | the installed wrapper | Path of the `dd-test-wrapper` binary that test binaries start. Set it when you run test binaries on another machine, or after moving the binary. |
| `DD_TEST_MODULE` | the Cargo package name | The test module of every test. Set it when you run test binaries without Cargo or nextest. |
| `DD_TEST_CRATE_NAME` | the test binary name | The crate name of every test, which names the test suites. Set it when you run test binaries without Cargo. The test module is still `DD_TEST_MODULE` when that is set, then `CARGO_PKG_NAME`, then this value. |
| `DD_TEST_OPTIMIZATION_PAYLOADS_IN_FILES` | `false` | Write the payloads as JSON files under `TEST_UNDECLARED_OUTPUTS_DIR` instead of sending them, so a build that runs its tests without network access can upload them. |
| `DD_TEST_OPTIMIZATION_BAZEL_TARGET_METADATA_FILE` | none | Runfiles path of a Bazel target metadata file. The run copies it to `TEST_UNDECLARED_OUTPUTS_DIR` as `bazel_target_metadata.json`. |
| `DD_TEST_READ_CACHE_DIR` | your user cache directory | Absolute directory path where test binaries of a run share Datadog responses and git metadata. |

## What is supported

| Datadog | Rust | Example |
| --- | --- | --- |
| Test session | one test binary, or one `cargo nextest run` | |
| Test module | Cargo package | `bytes` |
| Test suite | crate name and module path | `bytes::bytes_mut::tests` |
| Test | function name | `test_original_capacity_to_repr` |

- Tests marked `#[ignore]` are reported as skipped, with their reason when you give one.
- When you filter tests, test binaries without a matching test are not reported.
- The wrapper works with `RUSTC_WRAPPER` tools such as sccache. Dependencies stay cached, but workspace crates are not.
- Retries run in a new process of the same test binary, so a retried execution starts from the state the binary had before any test ran: statics, `OnceLock`s, runtimes and servers are fresh, and `std::process::id()` returns a new id. The first execution of a test runs in the test process.
- A retried execution does not see the state its earlier executions left in the process, such as a counter in a static. Move that state outside the process, such as to a file, when a retry needs it.
- A retried execution runs the test body on a thread with the test's name, like libtest, honoring `RUST_MIN_STACK`. Its output is shown with the other output of the test, and it goes straight to the terminal with `--nocapture`.
- A retry process that crashes, is killed, or exits before it reports its result makes that execution fail, with an `error.type` of `signal` or `exit`.
- If a new process cannot start, the retry runs in the test process and a warning explains why.

### cargo nextest

- A `cargo nextest run` is reported as one test session, with one module per package and one suite per suite name.
- With `--retries`, retried attempts are reported as retries with one final status. Suites, modules, and the session use each test's last attempt. Stopping early, such as with fail-fast, a timeout, or a cancelled run, can omit the final status of a retried test.
- `DD_CIVISIBILITY_TOTAL_FLAKY_RETRY_COUNT` applies to each test process, not to the whole run.
- Early Flake Detection does not enforce the run-wide new-test threshold.
- CI executors that terminate background processes right after the test command exits can drop session and suite results.

### Limitations

- Test Impact Analysis and code coverage are not supported.
- Only Cargo-built tests are supported (Bazel is not).
- Windows is not supported.
- Doctests, tests with a custom harness (`harness = false` or `#![test_runner]`), and test builds with `panic = "abort"` run normally, but are not reported.
- Results can be lost if the test process is killed with `SIGKILL`, or if Ctrl-C reaches the whole process group.
- Test binaries run without Cargo or nextest report the crate name as the test module. Set `DD_TEST_MODULE` to the package name so Early Flake Detection and Flaky Test Management match your tests.

## Troubleshooting

1. Check that `RUSTC_WORKSPACE_WRAPPER` points to `dd-test-wrapper`, that `DD_API_KEY` is set where the tests run, and that `DD_SITE` matches your Datadog site if you do not use `datadoghq.com`.
2. Run with `DD_TRACE_DEBUG=true` to print debug logs, including requests to Datadog, their timings, and their errors.
3. Look for warnings starting with `[dd-test warn]`. They explain why results were not sent, for example `tests are not reported to Datadog: DD_API_KEY is not set`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) to build and test the project, and to submit changes. To report a security vulnerability, see [SECURITY.md](SECURITY.md).

## License

This project is licensed under the [Apache License 2.0](LICENSE). Third-party dependencies and their licenses are listed in [LICENSE-3rdparty.csv](LICENSE-3rdparty.csv).
