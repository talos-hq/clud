---
name: clud-ghd
description: Spend GitHub's shared API quota carefully through ghd, and keep working when it runs out. Use when a gh or ghd call prints "ghd-refusal", "GitHub asked for a cooldown", github_cooldown, github_budget_low or "API rate limit exceeded", and before any script or loop that makes more than about 50 GitHub API calls (run history, job lists, log downloads).
triggers:
  - When gh or ghd refuses a call with github_cooldown, github_budget_low or ghd_busy, or exits 75
  - When GitHub answers "API rate limit exceeded" or HTTP 429
  - Before bulk GitHub reads such as CI history, job lists, annotations or log downloads
---
<!-- managed-by: clud -->

# GitHub API quota and ghd cooldowns

GitHub allows one user 5,000 REST calls an hour, shared by every session,
sub-agent and tool on that account. In a clud session `gh` may be routed
through `ghd`, which caches reads and stops calls when the quota is gone. A
cooldown that hits you was usually caused by another agent.

## When a call is refused

ghd ends stderr with one line and exits 75:

```text
ghd-refusal: {"refused":true,"reason":"github_cooldown","retry_after_seconds":1434}
```

The call was not sent. Repeating it early only gets the same refusal.

1. **Look at the cause.** These read local state and cost no quota:
   `ghd daemon status` shows the time left; `ghd stats` shows each caller's
   dispatches and refusals. If ghd dispatched far fewer calls than the quota,
   something else on the account spent it.
2. **Ask whether the task needs the API at all.** Often it does not:
   - a local clone answers history, blame, file and tag questions
     (`git log`, `git show`, `git grep`);
   - `git fetch` and `git clone` do not spend REST quota;
   - a project's own site or package registry often publishes its docs,
     checksums and downloads;
   - a file a previous call saved may already hold the answer.
3. **Do other work first.** Make the GitHub call the last step, not a gate in
   front of steps that do not depend on it.
4. **If only the API will do, wait once:** `ghd --wait SECONDS gh ...`
   (1 to 3600) sleeps and repeats the call itself when the retry time fits.
   Run it in the background when it outlasts a foreground call.
   `ghd pr-wait` and `ghd wait` pause during a cooldown and resume by
   themselves. Never write a sleep loop.
5. **Tell the user the time left and what you are doing meanwhile.**

`github_budget_low` means a quota bucket is empty or at its reserve; treat it
the same way. `ghd_busy` means all dispatch slots are taken; retry shortly
with a small `--wait`.

Do not send the same API traffic another way: no absolute path to the real
`gh`, no `curl` to `api.github.com`, no other token, no daemon restart to
clear the cooldown. The limit is per user, so this takes quota from every
other session. Do not trust `gh api rate_limit` over a refusal either: it has
reported 4,957 calls left while real calls got HTTP 403 with
`X-RateLimit-Remaining: 0`.

## Before a bulk read

One sub-agent once fetched the jobs of 1,532 workflow runs plus 855 logs with
eight threads, through the absolute path to `gh`. That emptied the quota and
stopped every session on the machine for 44 minutes.

- **Count first.** Estimate calls as items x pages. Above about 500, a tenth
  of the hourly quota, narrow the question: a shorter time window, one
  workflow, or a sample of failures.
- **Go through `ghd gh ...`**, never an absolute path to the real `gh`, so the
  cache and the shared limits apply. Scripts must call it by name too.
- **Filter on the server and batch.** Ask one list call for all the fields you
  need (`--json`, `per_page=100`) instead of one call per item. Use
  `ghd snapshot -R owner/repo` for a repository overview.
- **Do not fan out.** Parallel calls and parallel sub-agents spend the same
  quota faster.
- **Save every response to disk** and skip what is already there, so a rerun
  costs nothing.
- **Stop at the first refusal or 403.** Keep the partial result and report it;
  do not let the remaining items fail one by one.

If a refusal turns out to be a ghd or clud bug, file it with `/clud-improve` or
an issue on `forge-ci/ghd`, and fix it RED -> GREEN: add a test that fails
first, then change the code.
