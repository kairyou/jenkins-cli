select-project-prompt = 请选择要发布的项目
select-project-failed = 选择项目失败
no-projects-available = 未找到可用项目
get-projects-failed = 获取项目列表失败
get-job-parameters-failed = 获取任务参数失败
get-project-failed = 获取项目信息失败

prompt-input = 请输入{$name}
prompt-text = 请输入{$name} (Ctrl+J 换行)
prompt-select = 请选择{$name}
prompt-confirm = 请确认{$name}
prompt-password = 请输入{$name} (按回车键使用默认值)
prompt-select-branch = 请选择{$name}
manual-input = [*] 手动输入
polling-queue-item = 正在排队等待处理...

cancel-build-prompt = 当前有正在执行的构建, 是否终止构建?
cancelling-build = 正在终止构建...
current-build-id = 当前构建ID
build-cancelled = 构建已终止
cancel-build-failed = 终止构建失败
cancel-build-unconfirmed = 无法确认取消结果, 请前往 Jenkins 检查
check-build-status-failed = 无法检查构建状态
cancel-build-error = 取消构建失败: {$error}
build-already-completed = 构建已完成
downstream-jobs-detected = 检测到下游 Job:
downstream-build-not-found = 未找到下游 Job 的具体构建记录: {$name}
downstream-build-lookup-failed = 查找下游构建失败 {$name}: {$error}
downstream-build-title = 下游构建
following-downstream-build = 正在跟踪 {$name}

bye = Bye!

load-config-failed = 加载配置失败
fill-required-config = 请填写必要的配置信息 (url + (user & token) 或 cookie)
jenkins-login-instruction = 登录Jenkins,点击右上角头像获取User ID并生成API Token, 或提供可用的认证 Cookie
select-jenkins = 请选择Jenkins服务
select-jenkins-failed = 选择Jenkins服务失败
get-home-dir-failed = 获取主目录失败
config-file = 配置文件
read-config-file-failed = 无法读取配置文件
parse-config-file-failed = 解析配置文件失败
write-default-config-failed = 无法写入默认配置文件

action-prompt = 请选择
action-input = 输入 {$keys} 后回车; 直接回车 = {$default}
action-back = 返回
action-cancel = 取消
action-invalid = 输入无效, 请输入 {$keys}
action-build-now = 立即发布

last-build-params = 上次的构建参数
history-action-use-last = 使用上次参数发布
history-action-edit-last = 修改上次参数后发布
history-action-refill = 重新填写参数
select-parameter-source = 请选择参数来源
parameter-source-preset = 预设
parameter-source-last-build = 上次构建参数
parameter-source-reenter = 重新填写参数
parameter-source-new-preset = 新建预设
parameter-source-manage-presets = 管理预设
parameter-preset = 参数预设
parameter-preset-name = 参数预设名称
parameter-preset-name-empty = 参数预设名称不能为空
parameter-preset-saved = 已保存参数预设: {$name}
parameter-preset-updated = 已更新参数预设: {$name}
parameter-preset-deleted = 已删除参数预设: {$name}
parameter-preset-renamed = 已重命名参数预设: {$old} -> {$new}
parameter-preset-overwrite = 将覆盖已有参数预设: {$name}
preset-requires-job-url = --preset 需要 -U/--url 指向具体 Jenkins Job 地址
preset-not-found = 当前 Job 未找到参数预设: {$name}
preset-action-edit-update-current = 修改并更新预设后发布
preset-action-edit-save-as = 修改并另存预设后发布
preset-action-save-as = 另存为新预设并发布
manage-presets = 预设管理
preset-management = 预设管理 · 当前 Job
preset-list-item = {$name} · {$status}
preset-last-used = 最近使用: {$time}
preset-never-used = 从未使用
parameter-preset-exists = 参数预设已存在: {$name}
manage-preset-edit = 查看 / 编辑参数
manage-preset-delete = 删除预设
manage-preset-rename = 重命名预设
manage-preset-duplicate = 复制为新预设
manage-preset-update = 更新当前预设
manage-preset-save-as = 另存为新预设
delete-preset-confirm = 删除预设 "{$name}"?
no-parameter-presets = 暂无参数预设
params-changed-warning = 构建参数配置已变更
update-history-failed = 更新历史记录失败: {$error}
load-history-warning = 警告: 加载历史记录失败 ({$error}); 本次运行已禁用历史读写以保护原文件
update-preset-failed = 更新参数预设失败: {$error}
load-presets-failed = 加载参数预设失败
trigger-build-failed = 触发构建失败

git-bash-version-low = 检测到当前终端版本过低, 请升级 Git Bash 到最新版本:
git-win-download-link = 下载链接: https://gitforwindows.org/
alternative-solutions = 或者, 您可以尝试以下解决方案:
use-other-win-terminals = 1. 使用其他终端, 例如 Git CMD, PowerShell, cmd 等.
use-winpty = 2. 使用 winpty 命令启动程序, 例如:
winpty-example = winpty jenkins.exe
unsupported-terminal = 检测到不支持的终端, 请检查终端设置.

new-version-available = jenkins CLI 有新版本可用: { $version }
current-version = 当前版本: { $version }
update-instruction = 运行 `{ $command }` 或从 { $url } 安装

# History cleanup messages
history-cleanup = 自动清理失效历史({ $count }): { $names }
history-cleanup-error = 清理历史记录失败: { $error }
preset-cleanup = 自动清理失效参数预设({ $count }): { $names }
preset-cleanup-error = 清理参数预设失败: { $error }
