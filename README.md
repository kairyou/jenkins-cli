# jenkins-cli

Cross-platform CLI tool for triggering Jenkins builds. Written in Rust for high performance.

[![GitHub stars](https://img.shields.io/github/stars/kairyou/jenkins-cli?style=flat-square&logo=github&label=Stars)](https://github.com/kairyou/jenkins-cli/stargazers)

[English](README.md) | [中文](README_zh.md)

## Features

- Fast and efficient Jenkins job deployment
- Intuitive command-line interface with real-time console output
- Support for multiple Jenkins services, project filtering
- Common Jenkins operations support (e.g., triggering builds)
- High performance and cross-platform compatibility (Mac, Windows, Linux)
- Remembers last build parameters for quick re-runs
- Supports parameter presets for saving multiple reusable parameter sets per Job
- Optionally follows downstream builds triggered by the current build

### Demo

![Demo](./assets/demo.gif)

## Installation

To install the Jenkins CLI tool, use one of the following methods:

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/kairyou/jenkins-cli/main/scripts/install.sh)
```

Or use EdgeOne mirror (if GitHub is inaccessible)

```bash
bash <(curl -fsSL https://jenkins-cli.xhl.io/scripts/install.sh)
```

If you have Rust and Cargo installed, you can install Jenkins CLI directly from crates.io:

```bash
cargo install jenkins
```

Alternatively, you can download the binary file from the [Releases page](https://github.com/kairyou/jenkins-cli/releases).

TLS certificate verification is disabled by default for compatibility with
internal Jenkins deployments that use self-signed certificates.

## Usage

After setting up the configuration file (see [Configuration](#configuration) section), you can simply run:

```bash
jenkins
```

This command will:

1. Prompt you to select a Jenkins service (if multiple are configured)
2. Display a list of available projects
3. Select a project, then choose a parameter preset, last build parameters, or re-enter parameters
4. Trigger the build and show real-time console output

Ctrl+C behavior:
- During selection: go back to the previous step
- During queue/build: confirm whether to cancel
- Press twice quickly: force exit

You can also use command line arguments:

```bash
# Run with Jenkins project URL - Deploy project directly without selection
jenkins -U http://jenkins.example.com:8081/job/My-Job/ -u username -t api_token

# Run with Jenkins server URL - Show project list for selection and deploy
jenkins -U http://jenkins.example.com:8081 -u username -t api_token

# Run with Jenkins auth cookie (e.g. jwt_token) - Use only when API token is not accepted
jenkins -U http://jenkins.example.com:8081 --cookie "jwt_token=your-jwt"

# Run a specific job with a saved parameter preset
jenkins -U http://jenkins.example.com:8081/job/My-Job/ --preset your-preset-name
```

Available command line options:
- `-U, --url <URL>`: Jenkins server URL or project URL
- `-u, --user <USER>`: Jenkins username
- `-t, --token <TOKEN>`: Jenkins API token
- `-c, --cookie <COOKIE>`: Jenkins auth cookie (e.g. jwt_token=...)
- `--preset <PRESET>`: Use a saved parameter preset for the specified Jenkins job URL

Parameter presets can be saved from the CLI for common build parameter sets. When `enable_history` is enabled (default), `history` automatically records the most recent actual build parameters for each Job.

Runtime data is stored in:

```text
~/.jenkins-cli/history.toml   # automatically recorded last build parameters
~/.jenkins-cli/presets.toml   # user-saved parameter presets
```

When migrating legacy configuration or history, the CLI validates the converted data and saves the original bytes beside the source in `<filename>.bak`. Normal reads and saves do not create backups. Keep backups private because they can contain credentials or build parameters.

If a backup differs from the source, migration stops. Compare the files and move the backup to a safe location before retrying. If the CLI reports that it kept the old source after migration, check both files before removing it. The CLI prefers an existing current TOML file, so restoring a legacy source alone will not replace current data.

Concurrent CLI runs coordinate writes to `history.toml` and `presets.toml` via private `.history.toml.lock` and `.presets.toml.lock` files in `~/.jenkins-cli/` (kept alongside the data files; `.history.toml.lock` is not created when `enable_history = false`). `history.toml` tracks a per-build `run_id` so overlapping builds do not overwrite each other's parameters or `completed_at`, and interactive preset edits detect concurrent modifications or deletions and prompt to save under a new name, overwrite after confirmation, build once without saving, or cancel.

When persisting updated cookies back to `~/.jenkins.toml`, the CLI coordinates writes via a private `.jenkins.toml.lock` file beside the config (only created when cookie write-back runs, not on normal reads). Concurrent updates across different services or cookie keys are merged, while updates to the same key follow write order.

For troubleshooting, set `JENKINS_DEBUG=1` or `JENKINS_DEBUG=true` (`0`, `false`, empty, or unset disables it). Both normal HTTP error messages and debug logs emit only redacted metadata (such as HTTP status, error category, and counts/types) and do not print credentials, cookie values, URLs, custom header/parameter/cookie names, token lengths, or HTTP response bodies.

Before prompting or triggering a build, the CLI strictly validates Jenkins job parameter metadata from `/config.xml` (falling back to `/api/json` only on HTTP 403). Malformed XML/JSON, HTML login pages, or corrupted parameter definitions abort before submitting a build or overwriting saved history and presets.

When running non-interactively with `--preset`, the CLI checks saved preset values against current Jenkins parameter definitions. Invalid choice values, boolean values other than `true` or `false`, or a saved password parameter that Jenkins changed to a non-password parameter cause the command to exit with status 1 before submitting a build or updating history and preset usage; added or removed parameters emit a warning to stderr and proceed with merged parameters.

In interactive mode, reusing a preset, last build parameters, or editing a preset previews the reconciled submission parameters against current Jenkins definitions (`+` added, `-` removed, `!` invalid, with passwords redacted on both sides and `<DEFAULT>` / no-default omissions marked). Non-blocking drift disables empty-Enter submission (explicit `y` still builds, and removing all saved parameters requires an explicit default-No confirmation); blocking drift disables direct build/save actions and requires explicit re-entry without prefilling downgraded passwords or fallback choices/booleans.

## Configuration

Create a file named `.jenkins.toml` in your home directory with the following content:

```toml
# $HOME/.jenkins.toml
[config]
# locale = "en-US" # (optional), default auto detect, e.g. zh-CN, en-US
# enable_history = false # (optional), default true
# check_update = false # (optional), default true
# timeout = 30 # (optional), HTTP request timeout in seconds, default 30
# follow_downstream = false # (optional), default false, follow downstream builds triggered by the current build

[[jenkins]]
name = "SIT"
url = "https://jenkins-sit.example.com"
user = "your-username"
token = "your-api-token"
# includes = []
# excludes = []

# [[jenkins]]
# name = "PROD"
# url = "https://jenkins-prod.example.com"
# user = "your-username"
# token = "your-api-token"
# includes = ["frontend", "backend"]
# excludes = ["test"]
```

### Configuration Options

- `config`: Global configuration section
  - `locale`: Set language (optional), default auto detect, e.g. "zh-CN", "en-US"
  - `enable_history`: Remember last build parameters (optional), default `true`, set to `false` to disable. Applies to interactive menus and `-U`/`--url` (unless overridden per service). When disabled, `history.toml` is not created, migrated, read, or updated, while saved parameter presets (`presets.toml`) remain usable and track usage timestamps.
  - `check_update`: Automatically check for updates (optional), default true, set to false to disable
  - `timeout`: HTTP request timeout in seconds (optional), default 30
  - `follow_downstream`: Follow downstream builds triggered by the current build (optional), default false
- `jenkins`: Service configuration section (supports multiple services)
  - `name`: Service name (e.g., "SIT", "UAT", "PROD")
  - `url`: Jenkins server URL
  - `user`: Your Jenkins user ID
  - `token`: Your Jenkins API token
  - `includes`: List of strings or regex patterns to include projects (optional)
  - `excludes`: List of strings or regex patterns to exclude projects (optional)
  - `enable_history`: Remember build parameters (optional), overrides `[config].enable_history` for this service (`service > [config] > true`)
  - `cookie`: Optional, Jenkins auth cookie (e.g. jwt_token=...). Sends a Cookie header when set.
  - `cookie_refresh`: Optional, cookie auto-update configuration (updates the `cookie` value)
    - `url`: Refresh endpoint URL
    - `method`: HTTP method, default "POST"
    - `request`: Optional, request parameters (replaces `${cookie.<name>}` placeholders with values from the `cookie` field):
      - `headers`: Optional, extra request headers (for example `X-Client-Id = "your-client-id"`)
      - `query`: URL query parameters
      - `form`: x-www-form-urlencoded body parameters
      - `json`: JSON body payload (supports string/number/boolean/object/array)
    - `cookie_updates`: Optional, cookie updates extracted from the response (written back to the `cookie` field):
      - `body.json:<path>`: JSON body path, e.g. `body.json:data.refreshToken`
      - `header:<name>`: Response header name, e.g. `header:X-JWT-Token`
      - `body.regex:<pattern>`: Regex against response body, use capture group 1, e.g. `body.regex:token=([\\w.-]+)`

### Cookie Authentication (Optional)

Most users should use `user` + `token`. Cookie auth is an optional fallback for setups that do not accept API tokens.

Note: If you have an extra endpoint to refresh cookie values, configure `cookie_refresh` to call it and write back to `cookie`; otherwise you can ignore `cookie_refresh`.

```toml
[[jenkins]]
name = "Cookie-Refresh"
url = "https://jenkins.example.com"
cookie = "jwt_token=your-jwt"

[jenkins.cookie_refresh]
url = "https://auth.example.com/api/refresh-token"
method = "POST"
# Pick one request style:
# request.query = { refreshToken = "${cookie.jwt_token}" } # send via query params
request.json = { refreshToken = "${cookie.jwt_token}" } # send via JSON body
cookie_updates = { jwt_token = "body.json:data.refreshToken" }
```

Login API example (token returned in JSON body):

```toml
[[jenkins]]
name = "Login-Refresh"
url = "https://jenkins.example.com"

[jenkins.cookie_refresh]
url = "https://auth.example.com/api/auth/login"
method = "POST"
# Optional custom headers:
# request.headers = { X-Client-Id = "your-client-id" }
request.json = { username = "your-username", password = "your-encrypted-password", remember = true }
cookie_updates = { jwt_token = "body.json:data.token" }
```

### Project Filtering

You can configure `includes` or `excludes` under `[[jenkins]]` in `.jenkins.toml` to filter projects with regular expressions:

```toml
[[jenkins]]
# Empty lists (`[]`) mean no filtering.
# Use regex syntax such as `.*` instead of a bare glob `*`.
includes = ["frontend", "backend", "^api-"] # Include projects matching frontend, backend, or starting with api-
excludes = ["test", "dev", ".*-deprecated$"] # Exclude projects matching test, dev, or ending with -deprecated
```

Note: Regex patterns are case-sensitive unless specified otherwise (e.g., `(?i)` for case-insensitive matching). Filtering only affects the displayed project list and does not delete saved build history or parameter presets. Invalid regex patterns are validated only for the selected service when listing projects, so direct Job URLs (`-U`/`--url`) and other unselected services remain unaffected.

### Username and API Token

Your Jenkins username is typically the same as your login username for the Jenkins web interface.

To generate an API token:

1. Log in to your Jenkins server
2. Click on your name in the top right corner
3. Click on `Configure` in the left sidebar
4. In the `API Token` section, click `Add new Token`
5. Give your token a name and click "Generate"
6. Copy the generated token and paste it into your `.jenkins.toml` file

Note: Keep your API token secure. Do not share it or commit it to version control.

## TODOs

- [x] Support multiple Jenkins services
- [x] Support string and text parameter types
- [x] Support choice parameter type
- [x] Support boolean parameter type
- [x] Support password parameter type
- [x] Auto-detect current directory's git branch
- [x] Remember last selected project and build parameters
- [x] Save Job parameter presets
- [x] Follow downstream Jenkins builds
- [x] i18n support (fluent)
- [x] Automatically check for updates

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.
