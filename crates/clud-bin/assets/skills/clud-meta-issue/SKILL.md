---
name: clud-meta-issue
description: Create or organize a meta issue, parent issue, epic, umbrella issue, or issue with sub-issues using native GitHub sub-issues (POST repos/OWNER/REPO/issues/PARENT/sub_issues or gh issue create --parent). Always use whenever asked for a meta issue, parent issue, epic, roll-up, or sub-issues — never treat Markdown checkboxes or body links as a completed meta issue.
triggers:
  - When the user types "/clud-meta-issue"
  - When the user asks to "create a meta issue", "open a meta issue", "file a meta issue", or "meta-issue"
  - When the user asks to "create a parent issue", "parent issue", "parent-issue", or "issue with sub-issues"
  - When the user asks for an "epic", "umbrella issue", "tracking issue", or "sub-issues" / "sub issues" / "child issues"
  - When the user asks to "roll up" issues, "combine issues" under a parent, "convert an issue into a meta issue", or "split an issue into sub-issues"
---
<!-- managed-by: clud -->

# /clud-meta-issue

Keep tool output bounded (narrow searches, capped lists, ranged reads, bulk on disk, no identical repeats): https://github.com/talos-hq/clud/blob/main/docs/architecture/bounded-output.md

Create or roll up a **meta issue / parent issue** backed by **native GitHub sub-issues**. Whenever a user asks for a meta issue, parent issue, epic, umbrella issue, roll-up, or sub-issues — without needing magic phrasing like "where each sub issue is a sub issue" — native sub-issue links are mandatory.

## Non-negotiable rules

1. **Native GitHub sub-issues are mandatory.** Every child issue MUST be linked through GitHub's native Sub-Issues API (`POST repos/OWNER/REPO/issues/PARENT/sub_issues` with `-F sub_issue_id=ID`) or created directly as a child via `gh issue create --repo OWNER/REPO --parent PARENT ...`.
2. **Markdown checkboxes and body links are NEVER a completed meta issue.** A `- [ ] #123` task list or Markdown link in the parent body is optional coordination prose only. Never report a meta issue or roll-up as complete when children are only listed in Markdown.
3. **Verify both directions before reporting completion.** You MUST verify both `GET repos/OWNER/REPO/issues/PARENT/sub_issues` (`--paginate`) and `GET repos/OWNER/REPO/issues/CHILD/parent` for every requested child before claiming done.
4. **Never silently reparent.** Read each existing child's current parent before mutating. If a child already belongs to a *different* parent, report the conflict and stop — never silently reparent or pass `replace_parent`.
5. **Respect GitHub's cross-org limitation explicitly.** GitHub native sub-issues require parent and child to share the **same repository owner** (same org or user account). Never pretend cross-org Markdown links are native sub-issues.
6. **Two investigation rounds, no unnecessary interview.** Follow `/clud-issue`'s zero-interview research discipline: investigate the codebase in two rounds, put non-blocking judgment calls in `## Decisions`, and post directly without waiting for draft ratification.

## Code Change Rule

Every sub-issue representing a bug fix or feature implementation MUST include acceptance criteria requiring **RED -> GREEN** evidence: a focused failing test/repro before coding, followed by the implementation that turns that signal green.

## Workflow

### 1. Resolve scope, repo, parent, and children

1. Determine the target `OWNER/REPO`, whether the parent issue is new or existing, and which children are new vs. already filed.
2. Perform two focused investigation rounds (same discipline as `/clud-issue`) so the parent coordination summary and any new child issues cite real file paths, symbols, risks, and objective acceptance criteria.
3. Search for strong duplicates (`gh issue list --repo OWNER/REPO --search "<keywords>" --state all`) so you attach existing issues instead of duplicating them.

### 2. Inspect existing issues and parents before mutating

For every **existing** child issue `#CHILD`:

1. Confirm the issue exists and fetch its global numeric `id` (the REST sub-issues endpoint takes the global numeric `id`, **not** the `#CHILD` issue number):
   ```bash
   gh api repos/OWNER/REPO/issues/CHILD --jq '{id, number, state, title}'
   ```
2. Check its current parent:
   ```bash
   gh api repos/OWNER/REPO/issues/CHILD/parent
   ```
   - A `404` means "no parent" **only after** step 1 confirmed the child itself exists and is accessible.
   - If the child already points to the requested `PARENT`, treat it as already attached (idempotent no-op).
   - If the child points to a **different** parent, treat it as a conflict: report the conflicting parent and stop. Never silently reparent or pass `replace_parent`.

### 3. Create and attach native sub-issues

1. **Parent issue:** Create a new parent with `gh issue create --repo OWNER/REPO --title "..." --body "$(cat <<'EOF' ... EOF)"` only if one was not supplied. Write a concise coordination summary with high-level goals, ordering/dependencies, and `## Decisions` — not a duplicate progress checklist that drifts from GitHub's native sub-issue tracker.
2. **New child issues:** Either:
   - Create directly under the parent with `gh issue create --repo OWNER/REPO --parent PARENT --title "..." --body "$(cat <<'EOF' ... EOF)"`, or
   - Create the child first (useful when creating children before a new parent so a mid-creation failure never leaves an orphaned empty parent) and attach it via step 3.
3. **Existing (or newly created unattached) child issues:** Fetch each child's numeric `id` (`gh api repos/OWNER/REPO/issues/CHILD --jq .id`) and attach it:
   ```bash
   gh api --method POST repos/OWNER/REPO/issues/PARENT/sub_issues -F sub_issue_id=ID
   ```
   - Always pass the global numeric `id` (`-F sub_issue_id=ID` as an integer), never the issue number.
   - Pace bulk writes (small pause or sequential calls) to avoid GitHub secondary rate limits.

### 4. Bidirectional verification (mandatory before reporting done)

Both reads are part of the completion gate, not optional diagnostics:

1. **Parent -> children:**
   ```bash
   gh api --paginate repos/OWNER/REPO/issues/PARENT/sub_issues --jq '.[].number'
   ```
   Confirm every requested child number is present. An existing parent may already have unrelated children: preserve them and verify the *requested set is present*, not that the parent has no extras.
2. **Child -> parent (for every requested child):**
   ```bash
   gh api repos/OWNER/REPO/issues/CHILD/parent --jq '.number'
   ```
   Confirm each requested child reports `PARENT`.
3. **Partial failure handling:** If any creation, attachment, or verification call fails, **never** claim completion. Report the parent URL, every child successfully attached and verified, every unattached or unverified child number, and the exact API error so the user can retry safely.

## Cross-org and non-GitHub forge limitations

- **GitHub cross-org limitation (same repository owner required):** GitHub's native Sub-Issues API allows cross-repo sub-issues **only within the same repository owner** (same organization or user account). It **cannot** attach an issue in `org-a/repo-1` as a native sub-issue of a parent in `org-b/repo-2`.
  - When a request spans repositories under **different owners/orgs**, state this GitHub platform limitation explicitly.
  - Attach all same-owner children as verified native sub-issues.
  - List any cross-org companion issues in a clearly labeled **Cross-org tracking (GitHub does not support cross-org native sub-issues)** section so nobody mistakes them for native sub-issues.
- **Non-GitHub forges:** On a forge with native issue hierarchy (e.g., GitLab epics/work items), use its native CLI (`glab`, `tea`, etc.) and verify the native hierarchy. If the forge lacks native hierarchy or the required CLI/auth is missing, say clearly that a link-only tracker is not a native hierarchy — do not claim the meta issue roll-up is complete.

For GitHub REST details, see https://docs.github.com/en/rest/issues/sub-issues.

## When NOT to use `/clud-meta-issue`

- Filing a single standalone issue with no sub-issues -> use `/clud-issue`.
- Triaging or closing existing issues -> use `/clud-issue-triage`.
- Executing/implementing an existing meta issue -> use `/do <parent-url>` or `/grind`.

## Output

End with a concise summary containing:

1. Parent issue URL.
2. Verified native sub-issues (numbers + titles/URLs) confirmed via both `/sub_issues` and `/parent`.
3. Any cross-org references (explicitly noted as outside GitHub's same-owner sub-issue boundary) or partial-failure details if anything could not be attached.

After filing, offer the next step: "Run it now? `/do <parent-url>`". Filing a meta issue alone does not authorize implementing or publishing fixes.
