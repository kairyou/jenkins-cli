select-project-prompt = Select a project to deploy
select-project-failed = Failed to select project
no-projects-available = No available projects found
get-projects-failed = Failed to get projects
get-job-parameters-failed = Failed to get job parameters
get-project-failed = Failed to get project info

prompt-input = Enter {$name}
prompt-text = Enter {$name} (Ctrl+J for newline)
prompt-select = Select {$name}
prompt-confirm = Confirm {$name}
prompt-password = Enter {$name} (press Enter to use default)
prompt-select-branch = Select {$name}
manual-input = [*] Manual input
polling-queue-item = Task is in queue, please wait...

cancel-build-prompt = There is a build in progress. Do you want to cancel it?
cancelling-build = Cancelling the build...
current-build-id = Current build ID
build-cancelled = Build cancelled
cancel-build-failed = Failed to cancel build
cancel-build-unconfirmed = Unable to confirm cancellation status; please check Jenkins
check-build-status-failed = Failed to check build status
cancel-build-error = Failed to cancel build: {$error}
build-already-completed = Build already completed
downstream-jobs-detected = Downstream jobs detected:
downstream-build-not-found = Could not locate downstream build: {$name}
downstream-build-lookup-failed = Failed to locate downstream build {$name}: {$error}
downstream-build-title = Downstream build
following-downstream-build = Following {$name}

bye = Bye!

load-config-failed = Failed to load configuration
fill-required-config = Please fill in the required configuration (url + (user & token) or cookie)
jenkins-login-instruction = Log in to Jenkins, click on your avatar in the top right corner to get User ID and generate API Token, or provide a valid auth cookie
select-jenkins = Select Jenkins service
select-jenkins-failed = Failed to select Jenkins service
get-home-dir-failed = Failed to get home directory
config-file = Configuration file
read-config-file-failed = Failed to read configuration file
parse-config-file-failed = Failed to parse configuration file
write-default-config-failed = Failed to write default configuration file

action-prompt = Select an action
action-input = Enter {$keys} (Enter without input = {$default})
action-back = Back
action-cancel = Cancel
action-invalid = Invalid input. Enter {$keys}
action-build-now = Build now

last-build-params = Last build parameters
history-action-use-last = Build with last parameters
history-action-edit-last = Edit then build
history-action-refill = Re-enter parameters
select-parameter-source = Select parameter source
parameter-source-preset = preset
parameter-source-last-build = Last build parameters
parameter-source-reenter = Re-enter parameters
parameter-source-new-preset = New preset
parameter-source-manage-presets = Manage presets
parameter-preset = Parameter preset
parameter-preset-name = Parameter preset name
parameter-preset-name-empty = Parameter preset name cannot be empty
parameter-preset-saved = Saved parameter preset: {$name}
parameter-preset-updated = Updated parameter preset: {$name}
parameter-preset-deleted = Deleted parameter preset: {$name}
parameter-preset-renamed = Renamed parameter preset: {$old} -> {$new}
parameter-preset-overwrite = This will overwrite an existing parameter preset: {$name}
preset-requires-job-url = --preset requires -U/--url to point to a Jenkins job URL
preset-not-found = Parameter preset not found for this job: {$name}
preset-action-edit-update-current = Edit, update preset, then build
preset-action-edit-save-as = Edit, save new preset, then build
preset-action-save-as = Save as new preset and build
manage-presets = Preset management
preset-management = Preset management · Current job
preset-list-item = {$name} · {$status}
preset-last-used = Last used: {$time}
preset-never-used = Never used
parameter-preset-exists = Parameter preset already exists: {$name}
manage-preset-edit = View / edit parameters
manage-preset-delete = Delete preset
manage-preset-rename = Rename preset
manage-preset-duplicate = Duplicate as new preset
manage-preset-update = Update current preset
manage-preset-save-as = Save as new preset
delete-preset-confirm = Delete preset "{$name}"?
no-parameter-presets = No parameter presets
params-changed-warning = The build parameters have changed
update-history-failed = Failed to update history: {$error}
load-history-warning = Warning: failed to load build history ({$error}); history is disabled for this run to protect existing data
update-preset-failed = Failed to update parameter preset: {$error}
load-presets-failed = Failed to load parameter presets
trigger-build-failed = Failed to trigger build

git-bash-version-low = Detected low version of current terminal, please upgrade Git Bash to the latest version:
git-win-download-link = Download link: https://gitforwindows.org/
alternative-solutions = Alternatively, you can try the following solutions:
use-other-win-terminals = 1. Use other terminals, such as Git CMD, PowerShell, cmd, etc.
use-winpty = 2. Use the winpty command to start the program, for example:
winpty-example = winpty jenkins.exe
unsupported-terminal = Unsupported terminal detected, please check your terminal settings.

new-version-available = A new version of jenkins CLI is available: { $version }
current-version = Current version: { $version }
update-instruction = Run `{ $command }` or install from { $url }

# History cleanup messages
history-cleanup = Auto removed invalid history ({ $count }): { $names }
history-cleanup-error = History cleanup failed: { $error }
preset-cleanup = Auto removed invalid parameter presets ({ $count }): { $names }
preset-cleanup-error = Parameter preset cleanup failed: { $error }
