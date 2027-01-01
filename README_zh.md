# jenkins-cli

跨平台的Jenkins构建触发工具，采用Rust开发以提供卓越性能。

[![GitHub stars](https://img.shields.io/github/stars/kairyou/jenkins-cli?style=flat-square&logo=github&label=Stars)](https://github.com/kairyou/jenkins-cli/stargazers)

[English](README.md) | [中文](README_zh.md)

## 特性

- 快速高效部署 Jenkins 任务
- 直接用命令行发布，提供实时控制台输出
- 支持多个 Jenkins 服务，支持项目过滤
- 支持常见 Jenkins 操作（如触发构建）
- 高性能且跨平台支持（Mac、Windows、Linux）
- 支持记住上次构建参数，便于下次快速构建
- 支持参数预设，为同一个 Job 保存多组常用构建参数
- 可选跟踪当前构建触发的下游构建

### 演示

![Demo](./assets/demo.gif)

## 安装

安装 Jenkins CLI 工具，请使用以下方法之一：

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/kairyou/jenkins-cli/main/scripts/install.sh)
```

或使用 EdgeOne 镜像(如果无法访问 GitHub)

```bash
bash <(curl -fsSL https://jenkins-cli.xhl.io/scripts/install.sh)
```

如果已安装 Rust 和 Cargo，可以直接从 crates.io 安装：

```bash
cargo install jenkins
```

或者，可以从 [Releases 页面](https://github.com/kairyou/jenkins-cli/releases) 下载二进制文件。

为兼容使用自签名证书的内网 Jenkins，默认会关闭 TLS 证书校验。

## 使用

在设置好配置文件（见[配置](#配置)部分）后，可以直接运行：

```bash
jenkins
```

该命令将：

1. 提示选择一个 Jenkins 服务（如果配置了多个服务）
2. 显示可用的项目列表
3. 选择一个项目，选择参数预设、上次构建参数或重新填写参数
4. 触发构建并实时输出控制台日志

Ctrl+C 行为说明：
- 选择步骤中：返回上一步
- 排队/构建中：提示是否取消
- 快速连按两次：强制退出

或使用命令行参数：

```bash
# 使用 Jenkins 项目地址运行 - 无需选择直接发布指定项目
jenkins -U http://jenkins.example.com:8081/job/My-Job/ -u username -t api_token

# 使用 Jenkins 服务器地址运行 - 显示项目列表选择并发布
jenkins -U http://jenkins.example.com:8081 -u username -t api_token

# 使用 Jenkins Cookie（如 jwt_token） - 仅在 API token 不可用时使用
jenkins -U http://jenkins.example.com:8081 --cookie "jwt_token=your-jwt"

# 使用已保存的参数预设发布指定 Job
jenkins -U http://jenkins.example.com:8081/job/My-Job/ --preset your-preset-name
```

可用的命令行选项：
- `-U, --url <URL>`: Jenkins 服务器地址或项目 URL
- `-u, --user <USER>`: Jenkins 用户名
- `-t, --token <TOKEN>`: Jenkins API 令牌
- `-c, --cookie <COOKIE>`: Jenkins 认证 Cookie（如 jwt_token=...）
- `--preset <PRESET>`: 对指定 Jenkins Job URL 使用已保存的参数预设

参数预设可在 CLI 中保存，用于常用构建参数组合。开启 `enable_history`（默认开启）时，`history` 会自动记录每个 Job 最近一次实际构建参数。

运行时数据保存在：

```text
~/.jenkins-cli/history.toml   # 自动记录最近一次构建参数
~/.jenkins-cli/presets.toml   # 用户显式保存的参数预设
```

迁移旧配置或历史记录时，CLI 会先校验转换结果，再将原始内容完整备份到源文件旁的 `<完整文件名>.bak`。日常读写不会创建备份。备份可能包含凭据或构建参数，请妥善保管。

如果已有备份与源文件内容不同，迁移会停止。请先核对两份文件，将备份移到安全位置后再重试。若迁移后提示保留了旧源文件，请核对新旧文件后再决定是否清理。CLI 优先使用当前位置的 TOML 文件，单独还原旧源文件不会替换现有数据。

多个终端并发构建时，`history.toml` 与 `presets.toml` 的写入分别通过 `~/.jenkins-cli/.history.toml.lock` 和 `~/.jenkins-cli/.presets.toml.lock` 私有锁文件协调（保留在数据目录内，关闭 `enable_history` 时不会创建 `.history.toml.lock`）。`history.toml` 为每次构建记录独立 `run_id`，避免交错构建互相覆盖参数或误写 `completed_at`；交互式编辑预设时若检测到并发修改或删除，会保留草稿并提示换名另存、确认后覆盖最新、仅本次构建不保存或取消。

当需要把更新后的 Cookie 写回 `~/.jenkins.toml` 时，CLI 会通过配置文件旁的私有 `.jenkins.toml.lock` 协调写入（仅在触发 Cookie 回写时创建，普通读取不会创建）。不同服务或不同 Cookie 键的并发更新会合并保留，同一键按写入顺序生效。

排查问题时可设置 `JENKINS_DEBUG=1` 或 `JENKINS_DEBUG=true`（设为 `0`、`false`、空字符串或未设置时关闭）。普通 HTTP 报错和调试日志均只输出脱敏元数据（如 HTTP 状态码、错误分类与计数/类型），不会打印凭据、Cookie 值、URL、自定义请求头/参数/Cookie 名称、Token 长度或响应正文。

在参数交互或触发构建前，CLI 会严格校验从 `/config.xml`（仅在 HTTP 403 时回退 `/api/json`）读取的 Job 参数元数据；若遇到损坏的 XML/JSON、HTML 登录页或无效参数定义，会直接中止而不触发构建，也不覆盖已有历史记录与预设。

使用 `--preset` 非交互触发时，CLI 会按当前 Jenkins 参数定义校验已保存预设：若已保存的选项值失效、布尔值不是 `true` 或 `false`，或原密码参数在 Jenkins 端变为普通参数，命令会在触发构建及更新历史记录/预设使用时间前以退出码 1 报错退出；若仅新增或移除参数，则向 stderr 输出告警并按合并结果继续发布。

交互式复用预设、上次构建参数或管理编辑预设时，CLI 会先按当前 Jenkins 定义预览实际将提交的参数（使用 `+` 新增、`-` 移除、`!` 失效标记，密码双边脱敏并标注 `<DEFAULT>` 与无默认值不发送）。仅发生增删时禁止空回车直接发布（仍可显式输入 `y`，全部参数被移除时需默认否确认）；存在阻断项时禁用直接发布/免编辑另存，需经安全编辑重新输入且不预填原密码或默认回退选项/布尔值。

## 配置

在`$HOME`目录下创建一个名为`.jenkins.toml`的文件，内容如下：

```toml
# $HOME/.jenkins.toml
[config]
# locale = "en-US" # (可选), 默认自动检测，例如 zh-CN, en-US
# enable_history = false # (可选), 默认 true
# check_update = false # (可选), 默认 true
# timeout = 30 # (可选), HTTP 请求超时时间(秒), 默认 30
# follow_downstream = false # (可选), 默认 false, 跟踪当前构建触发的下游构建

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

### 配置选项

- `config`: 全局配置部分
  - `locale`: 设置语言 (可选), 默认自动检测，例如 "zh-CN", "en-US"
  - `enable_history`: 记录上次的构建参数 (可选)，默认 `true`，设为 `false` 禁用。对交互菜单和 `-U`/`--url` 均生效（可由具体服务覆盖）；禁用时不会创建、迁移、读取或更新 `history.toml`，显式保存的参数预设（`presets.toml`）仍可正常使用并记录使用时间
  - `check_update`: 自动检查更新 (可选), 默认 true, 设置为 false 以禁用
  - `timeout`: HTTP 请求超时时间(秒) (可选), 默认 30
  - `follow_downstream`: 跟踪当前构建触发的下游构建 (可选), 默认 false
- `jenkins`: 服务配置部分 (支持多服务)
  - `name`: Jenkins 服务名称 (例如 "SIT", "UAT", "PROD")
  - `url`: Jenkins 服务器地址
  - `user`: 你的 Jenkins User ID
  - `token`: 你的 Jenkins API token
  - `includes`: 包含项目的字符串或正则表达式列表 (可选)
  - `excludes`: 排除项目的字符串或正则表达式列表 (可选)
  - `enable_history`: 记录上次的构建参数 (可选)，设置后覆盖全局设置（优先级：服务设置 > `[config]` 全局 > 默认 `true`）
  - `cookie`: 可选，Jenkins 认证 Cookie（如 jwt_token=...）。设置后会发送 Cookie 头。
  - `cookie_refresh`: 可选，Cookie 自动更新配置（用于更新 `cookie` 值）
    - `url`: 刷新接口地址
    - `method`: HTTP 方法，默认 "POST"
    - `request`: 可选，请求参数（用 `cookie` 字段中的值替换 `${cookie.<name>}` 变量）：
      - `headers`: 可选，额外请求头（例如 `X-Client-Id = "your-client-id"`）
      - `query`: URL query 参数
      - `form`: x-www-form-urlencoded 表单参数
      - `json`: JSON body 参数（支持 string/number/boolean/object/array）
    - `cookie_updates`: 可选，从响应中提取并写回 `cookie` 字段的值：
      - `body.json:<path>`：JSON body 路径，例如 `body.json:data.refreshToken`
      - `header:<name>`：响应头名称，例如 `header:X-JWT-Token`
      - `body.regex:<pattern>`：对响应 body 使用正则，取第 1 个分组，例如 `body.regex:token=([\\w.-]+)`

### Cookie 认证（可选）

大多数场景建议使用 `user` + `token`。Cookie 认证用于不支持 API Token 的环境。

提示：如果有额外的接口用于刷新 cookie 值，可配置 `cookie_refresh` 调用并写回 `cookie`；否则可忽略 `cookie_refresh`。

```toml
[[jenkins]]
name = "Cookie-Refresh"
url = "https://jenkins.example.com"
cookie = "jwt_token=your-jwt"

[jenkins.cookie_refresh]
url = "https://auth.example.com/api/refresh-token"
method = "POST"
# 选择一种请求方式：
# request.query = { refreshToken = "${cookie.jwt_token}" } # 通过 query 传参
request.json = { refreshToken = "${cookie.jwt_token}" } # 通过 JSON body 传参
cookie_updates = { jwt_token = "body.json:data.refreshToken" }
```

登录接口示例（token 从 JSON body 返回）：

```toml
[[jenkins]]
name = "login-refresh"
url = "https://jenkins.example.com"

[jenkins.cookie_refresh]
url = "https://auth.example.com/api/auth/login"
method = "POST"
# 可选自定义请求头：
# request.headers = { X-Client-Id = "your-client-id" }
request.json = { username = "your-username", password = "your-encrypted-password", remember = true }
cookie_updates = { jwt_token = "body.json:data.token" }
```

### 项目过滤

可以在 `.jenkins.toml` 的 `[[jenkins]]` 配置段下设置 `includes` 或 `excludes`，通过正则表达式过滤项目：

```toml
[[jenkins]]
# 空列表（[]）表示不限制。
# 请使用正则表达式语法（如 `.*`），不要写成通配符 `*`。
includes = ["frontend", "backend", "^api-"] # 包含匹配 frontend、backend 或以 api- 开头的项目
excludes = ["test", "dev", ".*-deprecated$"] # 排除匹配 test、dev 或以 -deprecated 结尾的项目
```

注意：正则表达式模式默认区分大小写，除非另有指定（例如，使用 `(?i)` 进行不区分大小写的匹配）。过滤仅影响展示的项目列表，不会自动删除已保存的历史记录或参数预设。无效正则仅在当前选中服务需要拉取项目列表时校验并报错，不会影响直接指定 Job URL（`-U`/`--url`）或其他未选中的服务。

### 用户名和 API 令牌

Jenkins User ID 就是登录 Jenkins 网页界面的用户名。

生成 API 令牌的步骤：

1. 登录 Jenkins 服务器
2. 点击右上角的你的用户名
3. 在左侧边栏中点击`Configure`
4. 在 `API Token` 部分，点击 `Add new Token`
5. 为你的令牌命名，然后点击 "Generate"
6. 复制生成的令牌，并将其粘贴到你的`.jenkins.toml`文件中

注意：请妥善保管你的 API 令牌。不要分享或将其提交到版本控制系统中。

## TODOs

- [x] 支持多个 Jenkins 服务
- [x] 支持 string 和 text 类型参数
- [x] 支持 choice 类型参数
- [x] 支持 boolean 类型参数
- [x] 支持 password 类型参数
- [x] 自动读取当前目录 git 分支
- [x] 记录上次选择的项目/构建参数
- [x] 保存 Job 参数预设
- [x] 跟踪下游 Jenkins 构建
- [x] i18n 支持 (fluent)
- [x] 自动检查更新

## 许可证

本项目采用 MIT 许可证 - 详情请参阅 [LICENSE](LICENSE) 文件。
