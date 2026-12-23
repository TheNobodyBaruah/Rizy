# Where we differ from the PRD

The PRD (`Rizy — product requirements document.md`) is the specification, but its design decisions
may change when there is a better way. What the project is for does not change. Every difference is
listed here with its reason. Differences from before phase 4 are in the decision records in
`docs/adr/` and are not repeated here.

## Phase 4, Safety

### 1. A tool that runs inside Rizy says so

| | |
| --- | --- |
| **The PRD says** | The chosen sandbox tier is recorded in the audit log and the trace for every call (FR-6.1). |
| **We do** | The tier that was really used is recorded. A call that started no program is recorded as `in_process`, not as sandboxed. |
| **Why** | Some tools are ordinary code of Rizy itself and never enter a sandbox. Recording a sandbox for them would claim a protection that was not there. |
| **What stays** | Such a tool still does not run when the sandbox is broken or missing, and its call is still in both records. |

### 2. A call that cannot be written to the audit log does not run

| | |
| --- | --- |
| **The PRD says** | Every call is recorded. It does not say what happens if that fails. |
| **We do** | The call is refused and the run ends. |
| **Why** | Otherwise a full disk would be a way to work without leaving a trace. Sessions and traces already follow this rule. |

### 3. A time limit stops more than the process group

| | |
| --- | --- |
| **The PRD says** | A timeout kills the whole process group, not just the parent (FR-6.5). |
| **We do** | The whole sandbox is stopped, with every process in it. |
| **Why** | A program can leave its process group with one call (`setsid`) and would then survive. It cannot leave the sandbox. |

### 4. The whole `.git` folder is read-only

| | |
| --- | --- |
| **The PRD says** | Git hook folders are not visible in a sandbox (FR-6.3). |
| **We do** | Hooks are hidden, and nothing else in `.git` can be changed either, even in a project that may be written to. |
| **Why** | Git's settings can name commands and another hooks folder. A program that changes them gets its code run outside the sandbox the next time you use git. |
| **The price** | `git commit` does not work inside the sandbox. Phase 6 will need a tool of its own for that. |

### 5. Linux only, for now

| | |
| --- | --- |
| **The PRD says** | The native mechanism on each platform (FR-6.3). |
| **We do** | Linux, WSL included. On macOS, and on Windows itself, there is no sandbox yet, so no tool runs. |
| **Why** | We cannot test the others. Refusing is safe; an untested sandbox is not. |

### 6. Projects on a Windows drive cannot be given to a sandbox

| | |
| --- | --- |
| **The PRD says** | Credential folders and git hook folders are not visible at all (FR-6.3). It says nothing about Windows drives. |
| **We do** | Nothing under `/mnt/c` can be given to a sandboxed program. |
| **Why** | Files are hidden by name, and on such a drive one file has several names: `.ENV` also opens `.env`. We cannot hide a file there reliably, so we refuse. |
| **The price** | A project that Rizy works on must be on the Linux disk, for example in your Linux home folder. |

### 7. You can let programs see real credentials

| | |
| --- | --- |
| **The PRD says** | Sandboxes never receive real credentials, only placeholders (FR-6.6). |
| **We do** | That is the default. You can turn on single files and environment variables in your own settings, and off again. A project's settings cannot. |
| **Why** | The user decided this on 2026-12-23. Some programs work only with a real key, and it is the user's key and the user's choice. |
| **What stays** | Everything is off until you turn it on. The files cannot be changed, and Rizy's own settings can never be shown. The audit log names what each program could see. |
| **The price** | A program that sees a key can copy it into its output or into a file. Output goes to the model, which may be an online service. We remove the values of variables from the output, but not the contents of files, and a program that wants to can get around that. |

```toml
[sandbox]
credentials = true                             # leave this out, or set false, to turn it off
credential_files = ["~/.aws/credentials"]
credential_variables = ["HF_TOKEN"]
```

Part 3 of phase 4 adds placeholders, which let programs use a key without seeing it. That is safer
wherever it works.

### 8. The kernel checks paths while it opens them

| | |
| --- | --- |
| **The PRD says** | Paths are canonicalised and checked against an allowed root before any file operation (FR-6.2). |
| **We do** | We open the folder once, and the kernel (`openat2`) finds each file inside it and refuses to leave. Folders for a sandbox are opened when they are checked, and bubblewrap shows exactly those (`--ro-bind-fd`). |
| **Why** | Between a check and the use, another program can swap a folder for a link. Then the checked path leads somewhere else. |
| **The price** | It needs Linux and bubblewrap 0.10 or newer. An older one does not start, so no tool runs. |

### 9. A project can never name providers

| | |
| --- | --- |
| **The PRD says** | A cloned repository cannot redirect the provider endpoint without two separate consents (FR-6.7). |
| **We do** | A project's `providers.toml` is never used, whatever you agree to. |
| **Why** | The endpoint decides who receives your keys and prompts. Rule R7 already leaves that to the user, and one careless yes would be enough to lose a key. |
| **The price** | If a project needs a provider of its own, you add it to your own `~/.rizy/providers.toml`. |

### 10. Trust ends when a file changes

| | |
| --- | --- |
| **The PRD says** | Files are inspected by name and metadata only, then the user is asked (FR-6.7). It does not say how long the answer counts. |
| **We do** | The same, and then we save a hash of each file in the project's `.rizy` folder. If one changes, or a new one appears, the project is not trusted until you agree again. |
| **Why** | Otherwise a project could be harmless when you agree, and bring something else with the next `git pull`. |
| **The price** | You are asked again after each such change. |
