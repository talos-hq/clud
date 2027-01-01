"""Forward a PR head's prooft attestations to its merge-queue entry (DD-227).

    python -m ci.attest_queue --base SHA --queue-head SHA --queue-ref REF \
        --pr-head SHA [--github-output]

`merge_group` CI runs this from the *base* commit's `ci/` package (no code
from the queued PR is imported), with the hash-pinned prooft release on the
path. It decides whether the queue entry may reduce Clippy and the Dylint
legs in place exactly as a same-repo PR run does (DD-225/DD-226), and writes
the same `skip_<job>=true|false` outputs `prooft plan` writes.

Forwarding is sound only when every condition holds; any other case, any
missing fact and any error runs everything hosted:

1. the base's `ci-attestations-queue.toml` sets `forward = "on"`
   (`"shadow"` computes and reports the decision but reduces nothing);
2. the queue ref names a same-repository PR whose live head is the commit
   CI fetched;
3. GitHub verified that head's commit signature, and the signer is listed in
   the base's `signers`: the trailers are in the signed message, so the
   signature binds who wrote them;
4. the entry is the first of its group (its single parent is the base) and
   its tree equals the PR head's tree, so the queue would test exactly the
   bytes the trailers prove (prooft binds tree *and* parents; the parents
   necessarily differ in a squash queue commit, so equality of trees is the
   whole proof);
5. `prooft queue` (base policy, trust surfaces, stamps, age) agrees.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, TypedDict
from urllib.request import Request, urlopen

import tomllib

from ci.cancel_superseded import queue_pr
from ci.ci_types import StrMap, parse_object

QUEUE_POLICY = "ci-attestations-queue.toml"
MODES = ("off", "shadow", "on")
SIGNATURE_QUERY = """query($owner:String!,$name:String!,$number:Int!,$head:GitObjectID!) {
  repository(owner:$owner,name:$name) {
    pullRequest(number:$number) {
      headRefOid headRepository { nameWithOwner } baseRepository { nameWithOwner }
    }
    object(oid:$head) { ... on Commit { signature { isValid state signer { login } } } }
  }
}"""

#: `SignatureState` GitHub reports for a commit signature it verified.
_VALID_SIGNATURE = "VALID"


class SignatureVariables(TypedDict):
    owner: str
    name: str
    number: int
    head: str


class GraphQLRequest(TypedDict):
    query: str
    variables: SignatureVariables


@dataclass(frozen=True)
class SignatureReply:
    """The facts `SIGNATURE_QUERY` returns about one PR head."""

    failed: bool
    head_oid: str | None
    head_repository: str | None
    verified: bool
    signer: str


GraphQL = Callable[[str, SignatureVariables], SignatureReply]


def parse_signature_reply(text: str | bytes) -> SignatureReply:
    reply = parse_object(json.loads(text))
    repo = reply.child("data").child("repository")
    pr = repo.child("pullRequest")
    signature = repo.child("object").child("signature")
    signer = signature.child("signer").text("login") or ""
    return SignatureReply(
        failed=bool(reply.members.get("errors")),
        head_oid=pr.text("headRefOid"),
        head_repository=pr.child("headRepository").text("nameWithOwner"),
        verified=signature.members.get("isValid") is True
        and signature.text("state") == _VALID_SIGNATURE,
        signer=signer.lower(),
    )


class SkipMap(dict[str, bool]):
    """Mapping from policy job name to whether it may be skipped."""


class QueueMode(Enum):
    OFF = "off"
    SHADOW = "shadow"
    ON = "on"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> QueueMode:
        if not isinstance(value, str):
            raise ValueError(f"{QUEUE_POLICY}: forward must be one of {', '.join(MODES)}")
        try:
            return cls(value)
        except ValueError as exc:
            raise ValueError(f"{QUEUE_POLICY}: forward must be one of {', '.join(MODES)}") from exc


@dataclass(frozen=True)
class QueuePolicy:
    """The base's forwarding switch and signer allowlist."""

    mode: QueueMode
    signers: frozenset[str]


def parse_queue_policy(text: str | None) -> QueuePolicy:
    if text is None:
        return QueuePolicy(QueueMode.OFF, frozenset())
    raw = tomllib.loads(text)
    mode = QueueMode.from_wire(raw.get("forward", "off"))
    signers = raw.get("signers", [])
    if not isinstance(signers, list) or not all(isinstance(s, str) and s for s in signers):
        raise ValueError(f"{QUEUE_POLICY}: signers must be a list of GitHub logins")
    return QueuePolicy(mode, frozenset(s.lower() for s in signers))


@dataclass(frozen=True)
class Decision:
    """Which policy jobs the queue entry may reduce, and why."""

    mode: QueueMode
    detail: str
    skips: SkipMap

    @property
    def reason(self) -> str:
        return self.detail

    def live_skips(self) -> SkipMap:
        """Every policy job by short name; only `on` may skip one."""
        live = self.mode is QueueMode.ON
        return SkipMap({job.split(":", 1)[1]: live and skip for job, skip in self.skips.items()})

    def outputs(self) -> StrMap:
        """`skip_<job>` for every policy job; only `on` may say true."""
        return StrMap(
            {f"skip_{job}": "true" if skip else "false" for job, skip in self.live_skips().items()}
        )


def signer_problem(
    graphql: GraphQL, *, repository: str, number: int, pr_head: str, signers: frozenset[str]
) -> str | None:
    """None when `pr_head` is the live, same-repo head and an allowed signer signed it."""
    owner, name = repository.split("/", 1)
    reply = graphql(
        SIGNATURE_QUERY, {"owner": owner, "name": name, "number": number, "head": pr_head}
    )
    if reply.failed:
        return "GitHub GraphQL lookup failed"
    if reply.head_oid != pr_head:
        return f"PR #{number}'s live head is not the fetched {pr_head[:12]}"
    if reply.head_repository != repository:
        return "fork or unknown head repository"
    login = reply.signer
    if not reply.verified or not login:
        return "PR head has no GitHub-verified signature"
    if login not in signers:
        return f"signer {login} is not in the base's {QUEUE_POLICY} signers"
    return None


def judge(
    repo: Any,
    policy: QueuePolicy,
    *,
    base: str,
    queue_head: str,
    queue_ref: str,
    pr_head: str,
    repository: str,
    graphql: GraphQL,
    now: float | None = None,
) -> Decision:
    """Apply conditions 2-5 for `policy.mode`; the caller has applied 1."""
    jobs = tuple(repo.policy(base).jobs)
    hosted = SkipMap({job: False for job in jobs})
    number = queue_pr(queue_ref)
    if number is None:
        return Decision(policy.mode, f"{queue_ref!r} is not a merge-queue ref", hosted)
    problem = signer_problem(
        graphql, repository=repository, number=number, pr_head=pr_head, signers=policy.signers
    )
    if problem:
        return Decision(policy.mode, problem, hosted)
    pr, queued = repo.commit(pr_head), repo.commit(queue_head)
    if queued.parents != (repo.commit(base).sha,):
        return Decision(policy.mode, "not the first entry of its group (batched)", hosted)
    if queued.tree != pr.tree:
        return Decision(
            policy.mode, "queue tree differs from the PR head (branch behind main)", hosted
        )
    plan = repo.queue(pr_head=pr.sha, queue_head=queued.sha, base=base, now=now)
    skips = SkipMap({job.job: job.skip for job in plan.jobs})
    proven = ", ".join(job for job, skip in skips.items() if skip) or "nothing"
    return Decision(policy.mode, f"PR #{number} head {pr.sha[:12]}: proves {proven}", skips)


def open_repo(root: str) -> Any:
    """prooft's Repo with the queue switch added to the head trust surfaces."""
    from prooft.git import Git
    from prooft.repo import DEFAULT_SURFACES, Repo

    top = Git(Path(root)).run("rev-parse", "--show-toplevel").strip()
    return Repo(root=Path(top), surfaces=(*DEFAULT_SURFACES, QUEUE_POLICY))


def github_graphql(query: str, variables: SignatureVariables) -> SignatureReply:
    body: GraphQLRequest = {"query": query, "variables": variables}
    request = Request(
        "https://api.github.com/graphql",
        data=json.dumps(body).encode(),
        method="POST",
        headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urlopen(request, timeout=30) as response:
        return parse_signature_reply(response.read())


def _report(decision: Decision, github_output: bool) -> None:
    for job, skip in decision.live_skips().items():
        print(f"{'skip' if skip else 'run '} {job}")
    print(f"forwarding {decision.mode.to_wire()}: {decision.reason}")
    path = os.environ.get("GITHUB_OUTPUT")
    if github_output and path:
        with open(path, "a", encoding="utf-8") as handle:
            for key, value in decision.outputs().items():
                handle.write(f"{key}={value}\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    for flag in ("--base", "--queue-head", "--queue-ref", "--pr-head"):
        parser.add_argument(flag, required=True)
    parser.add_argument("--repository", default=os.environ.get("GITHUB_REPOSITORY", ""))
    parser.add_argument("-C", dest="root", default=".")
    parser.add_argument("--github-output", action="store_true")
    args = parser.parse_args(argv)
    repo = open_repo(args.root)
    policy = parse_queue_policy(repo.git.show(args.base, QUEUE_POLICY))
    if policy.mode is QueueMode.OFF:
        print(f"forwarding off ({QUEUE_POLICY} at the base); the queue runs every lane")
        return 0
    decision = judge(
        repo,
        policy,
        base=args.base,
        queue_head=args.queue_head,
        queue_ref=args.queue_ref,
        pr_head=args.pr_head,
        repository=args.repository,
        graphql=github_graphql,
    )
    _report(decision, args.github_output)
    return 0


if __name__ == "__main__":
    sys.exit(main())
