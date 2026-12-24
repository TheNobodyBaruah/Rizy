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

Placeholders (entries 11 and 12) let programs use a key without seeing it. That is safer wherever it
works.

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

### 11. The network gate opens HTTPS, and lets nothing else through

| | |
| --- | --- |
| **The PRD says** | A proxy on the host swaps a placeholder for the real secret on a request to that secret's own domain (FR-6.6). It does not say how the proxy can see into HTTPS. |
| **We do** | For each program, the gate makes a certificate authority that only this program trusts. Its key exists only in Rizy's memory. Only HTTPS on port 443 is let through, with HTTP/1.1, and only to host names that you list in full, such as `api.github.com`. |
| **Why** | Without opening HTTPS, the gate could neither put a key in nor see that a request is meant for another host. Every way that is closed is one less to check. |
| **The price** | Programs that ignore proxy settings, or that accept only certain certificates, cannot reach anything. WebSockets, `git` over SSH and patterns such as `*.example.com` do not work. |

### 12. Placeholders work in headers only, and answers are searched for keys

| | |
| --- | --- |
| **The PRD says** | The placeholder is swapped on a request to the secret's own domain. |
| **We do** | It is swapped in headers, also inside a user name and password. In an address, it is refused. In a body, it is sent as it is. Keys in an answer are replaced by stars. |
| **Why** | Servers write addresses into their logs. And a host that repeats what it was sent would hand the key to the program after all. |
| **The price** | Services that want the key in the address or in the body do not work this way. An answer that is compressed although we asked for plain text is refused. |

### 13. Who signs the audit log, and what that shows

| | |
| --- | --- |
| **The PRD says** | Outbound calls are written to the signed audit log (FR-6.6). |
| **We do** | Every entry is signed with a key beside the database, `audit.key`, together with the signature before it. A changed, missing, added or moved entry is noticed. A request that cannot be recorded is not sent. |
| **What it does not show** | That the newest entries were cut off by someone who also reset the database's own counter, unless you noted the newest signature somewhere else. And whoever can use your account can read the key and sign a false log. |
| **The price** | If the key is lost, the database does not open. It is never replaced silently, because then nobody could tell whether the old entries are real. |

```toml
[sandbox.network]                              # leave this out, and programs have no network
hosts = ["api.github.com", "huggingface.co"]

[[sandbox.network.secret]]                     # programs see a placeholder in this variable
variable = "HF_TOKEN"
hosts = ["huggingface.co"]
```

### 14. Files are copied into a virtual machine, not shared with it

| | |
| --- | --- |
| **The PRD says** | A lightweight virtual machine for untrusted CPU workloads (FR-6.4). It does not say how files get in and out. |
| **We do** | Before the program starts, the files it was granted are copied in. After it has ended, what it changed is copied back. If it is stopped, because its time is up for example, nothing is copied back. |
| **Why** | Firecracker cannot share folders, which is one reason why it is hard to break out of. What comes back passes through the process sandbox, so even a machine that was taken over can change only the files that were granted for writing, and no `.env` or git hook. |
| **The price** | At most 256 MB each way by default, and copying takes time. If you change a file while the program runs and the program changes it too, its version wins. A new file of yours is kept, even if the program removed its folder. If you cancel while results are being copied back, only some of them may arrive. |

### 15. A virtual machine reaches only the hosts that its program asks for, and gets no real key

| | |
| --- | --- |
| **The PRD says** | Sandboxes get placeholders, and a proxy swaps them (FR-6.6). Entry 7 added a switch with which you can show programs your real credentials. |
| **We do** | A program in a machine names the hosts that it needs, and each must also be in your settings. It uses the same gate and gets placeholders only for keys of those hosts. The switch for real credentials does not apply. |
| **Why** | These programs may be hostile, and one that has read a key can keep it. Most of them, such as a calculation, need no network at all. |
| **The price** | Untrusted programs that insist on a real credentials file do not work. |

### 16. Programs that need a graphics card are recognised, but refused

| | |
| --- | --- |
| **The PRD says** | A sandboxed GPU runtime for GPU workloads, selected automatically when a job declares the need (FR-6.4). |
| **We do** | The tier is selected automatically, but there is no such sandbox yet. So these programs are refused, and never run in a weaker one. |
| **Why** | It needs hardware and drivers that we could not test with. Something untested would only look safe. |
| **What is open** | The PRD's test that a GPU workload gets the device and nothing else. FR-6.4 is complete only when that passes. |

## Phase 5, Compute fabric

### 17. Proprietary data does not go to other computers

| | |
| --- | --- |
| **The PRD says** | A data class can keep a session away from cloud models (FR-3.6). It says nothing about jobs. |
| **We do** | Each job carries the class of its session. A job with proprietary data is refused if the settings send jobs to another computer. Google Colab is an exception, see 30. |
| **Why** | A service that runs a job gets its input files. That is the same data as in a prompt, and usually more of it. |
| **The price** | Such work can only use what this computer can do. There is no switch for a cluster of your own yet. |

### 18. On this computer, an interrupted job is started again, not attached again

| | |
| --- | --- |
| **The PRD says** | After Rizy was killed, a job is attached again on startup (FR-7.2). |
| **We do** | That is so for services that go on without us. On this computer the program ends together with Rizy. The job is found again and its program is started again. |
| **Why** | A sandbox that outlives Rizy would have nobody to enforce its time limit. That it ends with Rizy was decided in phase 4. |
| **What stays** | No job is lost, and none runs twice at the same time. |
| **The price** | The work since the last checkpoint is lost. A job without chunks starts from the beginning. |

### 19. An environment that is not there is a reason to refuse

| | |
| --- | --- |
| **The PRD says** | A job names a container image or a lock file for its environment (FR-7.1). |
| **We do** | A job can also say "whatever is installed". On this computer that is the only kind that runs. The others are refused. |
| **Why** | There is no container program in our sandboxes. Running the job with other programs than it names could give wrong results without anyone noticing. |
| **The price** | Two computers with different versions installed can give different results for the same job. |

### 20. Jobs have no network

| | |
| --- | --- |
| **The PRD says** | The same job submitted twice gives identical results (FR-7.1). It does not mention the network. |
| **We do** | A job gets its inputs by their hash and reaches nothing else. |
| **Why** | A download can change from one day to the next. And a job can be started again after a crash, which would repeat its requests. |
| **The price** | Whatever a program needs has to be an input. |

### 21. A job's time to live includes waiting

| | |
| --- | --- |
| **The PRD says** | The time to live is honoured (FR-7.2), without saying what it covers. |
| **We do** | It counts from the moment the job was submitted, also while Rizy is not running. After it, the job is stopped or not started at all. The time limit of the program is separate. |
| **Why** | Otherwise a forgotten job could start weeks later. |
| **The price** | A long queue can use up the time. A week is the default. If an agent asks for longer work, it is twice the time of the work, which can be at most 30 days. |

### 22. The number of processors is told, not enforced

| | |
| --- | --- |
| **The PRD says** | A job says how many processors it needs (FR-7.1). |
| **We do** | More than this computer has is refused. Otherwise the program is told the number in `RIZY_CPUS`, and nothing stops it from using more. Memory and time are enforced. |
| **Why** | Enforcing it needs cgroups, which do not work everywhere, such as in WSL without systemd. |
| **The price** | A program that ignores the number can slow down the others. |

### 23. The trace does not always hold the sandbox tier of a job

| | |
| --- | --- |
| **The PRD says** | The tier of every call is recorded in the trace (FR-6.1). |
| **We do** | The call that submits a job is recorded with its own tier, `in_process`. The tier of the job itself is in the audit log for each start, and with its results in the store. |
| **Why** | A job starts later, perhaps when no session is open. The published trace format has no field for it and does not change. |
| **The price** | Whoever has only a trace at the level `metadata` cannot see how a job was protected. |

### 24. The time limit of a job counts for each chunk

| | |
| --- | --- |
| **The PRD says** | A job has a time limit, and long simulations run as a chain of short chunks (FR-7.1). It does not say how the two fit together. |
| **We do** | The limit counts for each chunk. A job is refused if its time to live is shorter than the limit times the number of chunks. |
| **Why** | A chunk that hangs is noticed after minutes and not after days. Time lost through interruptions does not count against the program. |
| **The price** | Whoever wants to know the longest total time has to multiply. The approval of long jobs does that (FR-7.5). |

### 25. Finished chunks are kept, even if the job fails

| | |
| --- | --- |
| **The PRD says** | Each chunk uploads its output and a checkpoint (FR-7.1). It does not say what happens to them if a later one fails. |
| **We do** | If a job with chunks fails, is cancelled or expires, the outputs of its finished chunks and the latest checkpoint can still be collected. A job without chunks has no outputs unless it succeeded. |
| **Why** | Hours of good work can be in them. Each finished chunk ended without an error and is complete. |
| **The price** | A result can be only a part. The job says so, with the number of finished chunks. |

### 26. A job that is interrupted again and again is given up

| | |
| --- | --- |
| **The PRD says** | Interruption is a normal event, not an error (FR-7.3). |
| **We do** | That holds, but if the place loses the job 20 times without one finished chunk in between, the job fails and says that it may need shorter chunks. Closing Rizy does not count. |
| **Why** | It would never finish, and could cost money until it expires. |
| **The price** | A very unlucky job is given up although it could have worked. Its finished chunks are kept. |

### 27. A question without an answer is in the audit log, not in the trace

| | |
| --- | --- |
| **The PRD says** | The approval request and its outcome are written to the trace (FR-7.5). |
| **We do** | The audit log gets the request and the answer, each when it happens. The trace gets the decision, in the step of the first call that learns of it. |
| **Why** | The published trace format has only yes and no, and does not change. Writing "no" for a question that is still open would be false. The answer can also come when no session is open. |
| **The price** | Whoever has only the trace cannot see that a job is still waiting, except in the text of the tool's result at the level `full`. If no agent asks about the job again, the answer is only in the audit log. |

### 28. An approval covers an amount, and Rizy asks again beyond it

| | |
| --- | --- |
| **The PRD says** | Anything above a configured cost or duration pauses and asks (FR-7.5). It does not say what happens when interruptions make an approved job more expensive. |
| **We do** | The most that each start can cost is added up. Before a start that could go beyond the approved amount, the job pauses and asks again. If the price is unknown, a yes covers one start for each chunk that is left. The user is asked about time only once. |
| **Why** | A job may be interrupted up to 20 times for each chunk. One yes to 5 dollars could otherwise become many times that. |
| **The price** | A job on a service with interruptions can stop in the middle and wait for an answer. Its finished chunks and the latest checkpoint are kept. |

### 29. Waiting for an answer counts towards the time to live

| | |
| --- | --- |
| **The PRD says** | A job has a time to live (FR-7.1), and the pause survives a restart (FR-7.5). It does not say whether the pause counts. |
| **We do** | It counts. A job without an answer expires like any other job that is not done in time. |
| **Why** | A yes to a forgotten question should not start something weeks later that nobody needs any more. |
| **The price** | Whoever answers late has to submit the job again. Whoever answers just in time can pay for a job that then expires halfway. |

### 30. Every stored result has a data class

| | |
| --- | --- |
| **The PRD says** | A session can have a data class (FR-3.6), and results have a provenance record (FR-4.6). It does not say that results have a class. |
| **We do** | The record of a result also holds its class: the highest of its session and of everything it was made from. A session cannot use job inputs that are more sensitive than itself. Data without a class is treated like proprietary data: it goes to no other computer unless the user allows it for that service. For Google Colab, the user has allowed all data for now. |
| **Why** | Otherwise a session with public data could name a proprietary file as the input of a job, and nobody would notice when it leaves this computer. |
| **What stays** | Old records keep their identifiers and can still be read. Published trace formats are unchanged. |
| **The price** | Files stored before this have no class. A session with a class cannot use them as inputs of jobs, except one with proprietary data. Google can see what is sent to Colab. The audit log says for each start which class it had. |

### 31. On Colab, a filter for system calls takes the network away

| | |
| --- | --- |
| **The PRD says** | Heavy work runs in the same way everywhere (FR-7.1, FR-7.6). It does not say how a job is locked in on Colab. |
| **We do** | A program there runs without rights and behind a filter that refuses every new connection. If the filter cannot be set, the job does not run. |
| **Why** | Colab does not allow what we use on this computer (network namespaces). This is the strongest way that a real computer of Colab accepted. |
| **The price** | One layer less than here: a fault in the kernel of that computer could open a way out. Programs that use local sockets do not work. |

### 32. Results wait on Colab until Rizy fetches them

| | |
| --- | --- |
| **The PRD says** | On Colab there is a checkpoint after every chunk, with immediate upload (FR-7.4). |
| **We do** | Rizy fetches the results as soon as it sees the end of a chunk. If it is closed, they wait there for up to an hour. |
| **Why** | An upload from there would need a network and a key to a store on a computer that we do not control. Google Drive would need access to the user's files. |
| **The price** | If Rizy stays closed for longer, or Google takes the computer back before, that chunk is computed again. |

### 33. Programs that a model submits do not run on Colab unless the user allows it

| | |
| --- | --- |
| **The PRD says** | Untrusted programs belong in a virtual machine (FR-6.4). A job runs wherever the settings say (FR-7.1). |
| **We do** | All that a model submits counts as untrusted, and Colab refuses it. A setting, off by default, allows it. |
| **Why** | A Colab computer is a virtual machine that holds nothing else of the user. But the program shares it with keys of the notebook, and only the filter and the missing rights keep it from them and from the internet. |
| **The price** | Until the user turns it on, agents cannot use Colab. |

### 34. Only one version of the `colab` program is accepted

| | |
| --- | --- |
| **The PRD says** | Colab is used through its official command line program (FR-7.4). |
| **We do** | Only version 0.8.1 is used. With another one, new jobs are refused, and jobs that exist wait and say why. |
| **Why** | The program has no fixed format for its answers. Misreading one could start a second computer or leave one running. |
| **The price** | Each new version has to be checked before Rizy can use it. |
