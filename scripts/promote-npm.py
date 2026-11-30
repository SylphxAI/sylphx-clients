#!/usr/bin/env python3
"""Select/publish the smoke-verified registry versions, with monotonic readback."""
import io
import json
import os
import re
import subprocess
import sys
import time
import zipfile

PACKAGES = [f"@sylphx/cli-{p}" for p in ("linux-x64", "linux-arm64", "darwin-x64", "darwin-arm64")] + ["@sylphx/cli", "@sylphx/mcp"]


def stable(version):
    if not isinstance(version, str) or not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError(f"not a stable release: {version!r}")
    return tuple(map(int, version.split(".")))


def view(package):
    return json.loads(subprocess.check_output(["npm", "view", package, "dist-tags", "--json", "--prefer-online"], text=True))


def targets(cli, sdk):
    stable(cli)
    stable(sdk)
    return [(p, cli) for p in PACKAGES] + [("@sylphx/sdk", sdk)]


def eligible(items):
    # Read the full population before any write. Unknown or partially published
    # state fails; a newer candidate safely retires this older workflow run.
    superseded = False
    for package, version in items:
        tags = view(package)
        next_version = tags["next"]
        latest = tags["latest"]
        if stable(latest) > stable(version) or stable(next_version) > stable(version):
            superseded = True
        elif next_version != version:
            raise ValueError(f"{package} next={next_version}, expected {version}")
    return not superseded


def validate_candidate(candidate, run_id, attempt):
    cli, sdk, source = candidate['cli'], candidate['sdk'], candidate['source']
    stable(cli)
    stable(sdk)
    if candidate['tag'] != f"v{cli}" or not re.fullmatch(r"[0-9a-f]{40}", source):
        raise ValueError("invalid immutable production candidate")
    if (candidate['repository'] != os.environ['GITHUB_REPOSITORY']
            or candidate['run_id'] != str(run_id) or candidate['run_attempt'] != str(attempt)):
        raise ValueError("candidate receipt does not belong to the successful release attempt")
    return candidate


def github(path, *, pages=False, binary=False):
    args = ['gh', 'api', path]
    if pages:
        args += ['--paginate', '--slurp']
    data = subprocess.check_output(args, timeout=60)
    return data if binary else json.loads(data)


def candidate_job_times(run_path, run, attempt):
    jobs = [job for page in github(f'{run_path}/attempts/{attempt}/jobs?per_page=100', pages=True)
            for job in page['jobs'] if job['name'] == 'production-candidate']
    if len(jobs) != 1:
        return None
    job = jobs[0]
    if (job['run_id'] == run['id'] and job['run_attempt'] == attempt
            and job['head_sha'] == run['head_sha'] and job['status'] == 'completed'
            and job['conclusion'] == 'success' and job['started_at'] and job['completed_at']):
        return job['started_at'], job['completed_at']
    return None


def newest_successful_candidate():
    # Events only wake reconciliation. Collect receipts across all pages before
    # choosing the newest artifact per run; never fall back within a run.
    repo = os.environ['GITHUB_REPOSITORY']
    workflow = int(os.environ['RELEASE_WORKFLOW_ID'])
    by_run = {}
    for page in github(f'repos/{repo}/actions/artifacts?per_page=100', pages=True):
        for artifact in page['artifacts']:
            match = re.fullmatch(r'production-candidate-([1-9][0-9]*)', artifact['name'])
            if not match:
                continue
            run_id, attempt = artifact['workflow_run']['id'], int(match[1])
            newest_attempt, receipts = by_run.get(run_id, (0, {}))
            if attempt > newest_attempt:
                by_run[run_id] = attempt, {artifact['id']: artifact}
            elif attempt == newest_attempt:
                receipts[artifact['id']] = artifact

    candidates = []
    for run_id, (attempt, receipts) in by_run.items():
        if all(artifact['expired'] for artifact in receipts.values()):
            continue
        run_path = f'repos/{repo}/actions/runs/{run_id}'
        run = github(run_path)
        latest = run['run_attempt']
        if (run['workflow_id'] != workflow or run['path'] != '.github/workflows/release.yml'
                or run['event'] not in ('push', 'workflow_dispatch')
                or run['status'] != 'completed' or run['conclusion'] != 'success'
                or run['repository']['full_name'] != repo or run['head_repository']['full_name'] != repo):
            continue
        if run['id'] != run_id or attempt > latest:
            raise ValueError('Release attempt identity disagrees with artifact')
        if len(receipts) != 1:
            raise ValueError('multiple production candidate receipts for one Release attempt')
        artifact, = receipts.values()
        if artifact['workflow_run']['head_sha'] != run['head_sha']:
            raise ValueError('Release head disagrees with artifact')
        if attempt < latest:
            # GitHub can assign reused jobs new IDs, but preserves their
            # execution timestamps. A re-executed job needs its own receipt.
            original = candidate_job_times(run_path, run, attempt)
            if original is None or original != candidate_job_times(run_path, run, latest):
                continue
        if not 0 < artifact['size_in_bytes'] <= 65536:
            raise ValueError('invalid production candidate receipt size (limit 64 KiB)')
        raw = github(f"repos/{repo}/actions/artifacts/{artifact['id']}/zip", binary=True)
        if len(raw) > 65536:
            raise ValueError('production candidate receipt exceeds 64 KiB')
        with zipfile.ZipFile(io.BytesIO(raw)) as archive:
            if archive.namelist() != ['production-candidate.json']:
                raise ValueError('invalid production candidate archive inventory')
            if archive.getinfo('production-candidate.json').file_size > 16384:
                raise ValueError('production candidate JSON exceeds 16 KiB')
            candidate = json.loads(archive.read('production-candidate.json'))
        validate_candidate(candidate, run_id, attempt)
        # Dispatch can run release control on a different commit from the tag.
        if run['event'] == 'push' and candidate['source'] != run['head_sha']:
            raise ValueError('published source disagrees with Release tag push')
        candidates.append(candidate)
    if not candidates:
        raise ValueError('no retained successful Release receipt; production state UNKNOWN')
    candidate = max(candidates, key=lambda c: stable(c['cli']))
    newest = [c for c in candidates if c['cli'] == candidate['cli']]
    if any((c['sdk'], c['source']) != (candidate['sdk'], candidate['source']) for c in newest):
        raise ValueError('successful receipts disagree on immutable release source')
    # Retention is three days. Never fall back to an older receipt if the newest
    # published next has no current successful proof (including a still-running
    # release); its eventual completion wakes this same reconciliation again.
    if view('@sylphx/cli')['next'] != candidate['cli']:
        raise ValueError('newest npm next lacks a matching successful Release receipt')
    return candidate


def select():
    candidate = newest_successful_candidate()
    cli, sdk, source = candidate['cli'], candidate['sdk'], candidate['source']
    ok = eligible(targets(cli, sdk))
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        out.write(f"version={cli}\nsdk={sdk}\nsource={source}\neligible={str(ok).lower()}\n")
    print(f"newest successful production candidate CLI={cli} SDK={sdk} source={source} eligible={ok}")


def promote(cli, sdk):
    items = targets(cli, sdk)
    # Recheck after smoke: next may have advanced while the consumer ran.
    if not eligible(items):
        raise ValueError("candidate superseded during production smoke; no writes")
    for package, version in items:
        observed = view(package)
        if stable(observed['latest']) > stable(version) or stable(observed['next']) > stable(version):
            raise ValueError(f"{package} already current at newer version; refusing stale promotion")
        if observed['latest'] == version:
            print(f"readback: {package} latest = {version} (already current)", flush=True)
            continue
        if observed['next'] != version:
            raise ValueError(f"{package} next changed before write; refusing promotion")
        subprocess.run(["npm", "dist-tag", "add", f"{package}@{version}", "latest"], check=True)
        for attempt in range(13):
            readback = view(package)['latest']
            if stable(readback) > stable(version):
                raise RuntimeError(f"{package} readback disagrees: latest={readback}, expected {version}")
            if readback == version:
                print(f"readback: {package} latest = {version}", flush=True)
                break
            if attempt < 12:
                time.sleep(5)
        else:
            raise RuntimeError(f"{package} latest is not {version} after 60 s")


if __name__ == "__main__":
    if sys.argv[1:] == ["select"]:
        select()
    elif sys.argv[1:] == ["promote"]:
        promote(os.environ["V"], os.environ["S"])
    else:
        sys.exit("usage: promote-npm.py select | promote")
