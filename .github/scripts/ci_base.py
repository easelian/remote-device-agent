"""Select the tested Git interval for one Actions workflow (standard library only)."""
import json
import os
import re
import subprocess
import urllib.request
from pathlib import Path


def git(*args):
    return subprocess.check_output(["git", *args])


def previous(env):
    workflow = env["GITHUB_WORKFLOW_REF"].split("@")[0].rsplit("/", 1)[1]
    url = (f"{env['GITHUB_API_URL']}/repos/{env['GITHUB_REPOSITORY']}/actions/workflows/"
           f"{workflow}/runs?branch=main&event=push&status=success&per_page=100")
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {env['GH_TOKEN']}"})
    with urllib.request.urlopen(req, timeout=8) as response:
        runs = json.load(response)["workflow_runs"]
    for run in runs:
        sha = run["head_sha"]
        if (run["conclusion"] == "success" and run["event"] == "push"
                and run["head_branch"] == "main" and run["id"] < int(env["GITHUB_RUN_ID"])
                and sha != env["GITHUB_SHA"] and re.fullmatch("[0-9a-f]{40}", sha)):
            return sha
    raise ValueError("no prior successful push")


def changes(env, baseline=previous):
    try:
        event, head = env["GITHUB_EVENT_NAME"], env["GITHUB_SHA"]
        if env.get("RELEASE_CANDIDATE") == "true":
            return None
        if event == "pull_request":
            pr = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text())["pull_request"]
            head = pr["head"]["sha"]
            base = git("merge-base", pr["base"]["sha"], head).decode().strip()
        elif event == "push" and env["GITHUB_REF"] == "refs/heads/main":
            base = baseline(env)
            git("merge-base", "--is-ancestor", base, head)
        else:
            return None
        raw = git("diff", "--no-renames", "--name-only", "-z", base, head, "--")
        print(f"Compared {base}..{head}")
        return {os.fsdecode(path) for path in raw.split(b"\0") if path}
    except (KeyError, OSError, ValueError, TypeError, subprocess.CalledProcessError) as error:
        print(f"No reliable CI baseline ({type(error).__name__}), running full regression")
        return None


def report(plan):
    records = [f"{key}={json.dumps(value, separators=(',', ':'))}" for key, value in plan.items()]
    print(*records, sep="\n")
    for name in ("GITHUB_OUTPUT", "GITHUB_STEP_SUMMARY"):
        if name in os.environ:
            with open(os.environ[name], "a") as out:
                print(*records, sep="\n", file=out)
