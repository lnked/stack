"""Preview or apply a GitHub issues snapshot using the authenticated gh CLI."""

import argparse
import json
import re
import subprocess
from pathlib import Path

from local_api import request

QUERY = """
query($owner:String!, $name:String!, $endCursor:String) {
  repository(owner:$owner, name:$name) {
    issues(first:40, after:$endCursor, states:OPEN) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number title
        labels(first:100) { totalCount nodes { name } }
        blockedBy(first:100) { totalCount nodes { number state repository { nameWithOwner } } }
        closedByPullRequestsReferences(first:100) { totalCount nodes { url } }
      }
    }
  }
}
"""


def snapshot(repo):
    owner, name = repo.split("/")
    pages = subprocess.check_output(
        [
            "gh",
            "api",
            "graphql",
            "--paginate",
            "--slurp",
            "-f",
            "query=" + QUERY,
            "-f",
            "owner=" + owner,
            "-f",
            "name=" + name,
        ]
    )
    for page in json.loads(pages):
        if page.get("errors"):
            raise ValueError("Incomplete GitHub snapshot")
        yield from page["data"]["repository"]["issues"]["nodes"]


def proposal(issue, repo, config, coordinate):
    def nodes(field):
        data = issue[field]
        if len(data["nodes"]) != data["totalCount"]:
            raise ValueError(f"Incomplete {field} for #{issue['number']}")
        return data["nodes"]

    base = {
        "number": issue["number"],
        "title": issue["title"],
        "prs": sorted(pr["url"] for pr in nodes("closedByPullRequestsReferences")),
    }
    if not coordinate:
        return base
    labels = [item["name"] for item in nodes("labels")]
    priorities = config.get("priorities", {})
    paths = config.get("paths", {})
    blockers = [b for b in nodes("blockedBy") if b["state"] == "OPEN"]
    if any(b["repository"]["nameWithOwner"].lower() != repo for b in blockers):
        raise ValueError(
            f"Cross-repository dependency on #{issue['number']}. Resolve manually."
        )
    return {
        **base,
        "requires": sorted(b["number"] for b in blockers),
        "priority": max(
            (priorities[label] for label in labels if label in priorities), default=0
        ),
        "paths": sorted({path for label in labels for path in paths.get(label, [])}),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project")
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--port", type=int, default=7878)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--coordinate", action="store_true")
    parser.add_argument(
        "--close-completed",
        action="store_true",
        help="Also close mapped open GitHub issues for completed tasks with --apply",
    )
    args = parser.parse_args()
    config = json.loads(args.config.read_text())[args.project]
    repo = config["repo"].lower()
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]*/[a-z0-9_.-]+", repo):
        parser.error("Expected owner/repository")
    batch = {
        "repo": repo,
        "project": args.project,
        "apply": args.apply,
        "coordinate": args.coordinate,
        "issues": [proposal(i, repo, config, args.coordinate) for i in snapshot(repo)],
    }
    rows = request(args.port, "/github", batch)
    for row in rows:
        task = row["task"]
        if (
            args.close_completed
            and task["status"] == "done"
            and row["action"] == "unchanged"
        ):
            row["outbound"] = "close"
            if args.apply:
                subprocess.run(
                    ["gh", "issue", "close", str(row["number"]), "--repo", repo],
                    check=True,
                    stdout=subprocess.DEVNULL,
                )
        print(json.dumps(row, ensure_ascii=False))


if __name__ == "__main__":
    main()
