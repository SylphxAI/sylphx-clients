#!/usr/bin/env python3
"""Regression coverage for promotion, lag, and the actual consumer smoke."""
from datetime import datetime, timezone
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest
import zipfile
from unittest.mock import patch

HERE = Path(__file__).parent


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace('-', '_'), HERE / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


promotion = load('promote-npm')
monitor = load('check-npm-promotion-lag')


class Promotion(unittest.TestCase):
    def test_published_source_receipt_not_dispatch_control_head(self):
        workflow = (HERE.parent / '.github/workflows/release.yml').read_text()
        producer = textwrap.dedent(workflow.split("python3 - <<'PYTHON'\n", 1)[1].split('          PYTHON', 1)[0])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for path, version in [('cli/npm/cli/package.json', '1.2.3'), ('typescript/package.json', '2.3.4')]:
                dest = root / path
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(json.dumps({'version': version}))
            for args in [('init', '-b', 'main'), ('add', '.'), ('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.com', 'commit', '-m', 'Fixture')]:
                subprocess.run(['git', *args], cwd=root, check=True, capture_output=True)
            source = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=root, text=True).strip()
            env = {**os.environ, 'TAG': 'v1.2.3', 'GITHUB_REPOSITORY': 'SylphxAI/sylphx-clients',
                   'GITHUB_RUN_ID': '123', 'GITHUB_RUN_ATTEMPT': '2', 'RUNNER_TEMP': directory,
                   'GITHUB_SHA': 'b' * 40, 'RELEASE_RUN_ID': '123', 'RELEASE_RUN_ATTEMPT': '2',
                   'GITHUB_OUTPUT': str(root / 'outputs')}
            subprocess.run(['python3', '-I', '-c', producer], cwd=root, env=env, check=True)
            receipt = root / 'production-candidate.json'
            self.assertEqual(json.loads(receipt.read_text())['source'], source)
            with patch.dict(os.environ, env), patch.object(promotion, 'eligible', return_value=True), \
                 patch.object(promotion, 'newest_successful_candidate', return_value=promotion.validate_candidate(json.loads(receipt.read_text()), 123, 2)):
                promotion.select()
                self.assertIn(f'source={source}', (root / 'outputs').read_text())
            data = json.loads(receipt.read_text())
            data['run_attempt'] = '1'
            receipt.write_text(json.dumps(data))
            with patch.dict(os.environ, env), patch.object(promotion, 'eligible') as eligibility:
                with self.assertRaisesRegex(ValueError, 'successful release attempt'):
                    promotion.validate_candidate(data, 123, 2)
                eligibility.assert_not_called()

    def test_workflow_preserves_pending_events_and_smoke_gate(self):
        workflow = (HERE.parent / '.github/workflows/promote.yml').read_text()
        self.assertIn('queue: max', workflow)
        self.assertIn("github.event.workflow_run.conclusion == 'success'", workflow)
        self.assertIn("github.event.workflow_run.event == 'workflow_dispatch'", workflow)
        self.assertIn('RELEASE_WORKFLOW_ID: ${{ github.event.workflow_run.workflow_id }}', workflow)
        self.assertIn('GH_TOKEN: ${{ github.token }}', workflow)
        self.assertIn('needs: smoke', workflow)
        self.assertIn("if: needs.smoke.outputs.eligible == 'true'", workflow)
        self.assertIn('needs: [smoke, promote]', workflow)

    def add_receipt(self, api, run_id, attempt, cli, /, *, page=1, **changes):
        source = api[f'runs/{run_id}']['head_sha'] if api[f'runs/{run_id}']['event'] == 'push' else '1' * 40
        candidate = {'repository': 'example/clients', 'run_id': str(run_id), 'run_attempt': str(attempt),
                     'cli': cli, 'sdk': '2.3.4', 'tag': f'v{cli}', 'source': source, **changes}
        content = io.BytesIO()
        with zipfile.ZipFile(content, 'w') as archive:
            archive.writestr('production-candidate.json', json.dumps(candidate))
        artifact_id = run_id * 10 + attempt
        api[f'artifacts/{artifact_id}/zip'] = content.getvalue()
        artifact = {'id': artifact_id, 'name': f'production-candidate-{attempt}', 'expired': False,
                    'size_in_bytes': len(content.getvalue()),
                    'workflow_run': {'id': run_id, 'head_sha': api[f'runs/{run_id}']['head_sha']}}
        api['artifacts?per_page=100'][page]['artifacts'].append(artifact)
        return artifact

    def registry_fixture(self, *, receipt_attempt=2, event='workflow_dispatch', **receipt_changes):
        repo = {'full_name': 'example/clients'}
        api = {'artifacts?per_page=100': [{'artifacts': [{'name': 'binary'}]}, {'artifacts': []}]}
        runs = [(100, '1.9.0', 'push', 1, 0), (101, '1.10.0', event, receipt_attempt, 1)]
        for run_id, cli, trigger, attempt, page in runs:
            api[f'runs/{run_id}'] = {
                'id': run_id, 'run_attempt': attempt, 'workflow_id': 77, 'path': '.github/workflows/release.yml',
                'event': trigger, 'status': 'completed', 'conclusion': 'success', 'head_sha': 'f' * 40,
                'repository': repo, 'head_repository': repo}
            self.add_receipt(api, run_id, attempt, cli, page=page, **(receipt_changes if run_id == 101 else {}))
        return api, {'next': '1.10.0', 'latest': '1.8.0'}

    def read_candidate(self, api, tags):
        repo = 'example/clients'

        def github(path, *, pages=False, binary=False):
            payload = api[path.removeprefix(f'repos/{repo}/actions/')]
            self.assertEqual(pages, isinstance(payload, list))
            self.assertEqual(binary, isinstance(payload, bytes))
            return payload

        with patch.dict(os.environ, {'GITHUB_REPOSITORY': repo, 'RELEASE_WORKFLOW_ID': '77'}), \
             patch.object(promotion, 'github', side_effect=github), patch.object(promotion, 'view', return_value=tags):
            return promotion.newest_successful_candidate()

    def partial_rerun(self):
        api, tags = self.registry_fixture(receipt_attempt=1, event='push')
        run = api['runs/101']
        api['runs/101/attempts/1'] = dict(run, conclusion='failure')
        run['run_attempt'] = 2
        for attempt in (1, 2):
            common = {'run_id': 101, 'run_attempt': attempt, 'head_sha': run['head_sha'], 'status': 'completed'}
            candidate = dict(common, id=100 + attempt, name='production-candidate', conclusion='success',
                             started_at='2026-01-01T01:00:00Z', completed_at='2026-01-01T01:00:08Z')
            api[f'runs/101/attempts/{attempt}/jobs?per_page=100'] = [{'jobs': [
                dict(common, name='npm', conclusion='success'),
                dict(common, name='crates', conclusion='failure' if attempt == 1 else 'success'),
            ]}, {'jobs': [candidate]}]
        return api, tags

    def test_old_completion_selects_newest_successful_receipt_across_pages(self):
        candidate = self.read_candidate(*self.registry_fixture())
        # The dispatch control head is deliberately ffff, never the receipt source.
        self.assertEqual((candidate['cli'], candidate['source']), ('1.10.0', '1' * 40))

    def test_failed_only_rerun_can_reuse_receipt_from_failed_attempt(self):
        candidate = self.read_candidate(*self.partial_rerun())
        self.assertEqual((candidate['run_id'], candidate['run_attempt'], candidate['cli']), ('101', '1', '1.10.0'))

    def test_reused_receipt_still_cannot_downgrade_latest(self):
        candidate = self.read_candidate(*self.partial_rerun())
        with patch.object(promotion, 'view', return_value={'next': candidate['cli'], 'latest': '1.11.0'}), \
             patch.object(promotion, 'targets', return_value=[('p', candidate['cli'])]), \
             patch.object(promotion.subprocess, 'run') as write:
            with self.assertRaisesRegex(ValueError, 'no writes'):
                promotion.promote(candidate['cli'], candidate['sdk'])
            write.assert_not_called()

    def test_rerun_requires_proof_of_the_same_successful_candidate_job(self):
        for attempt, changes in [(1, {'conclusion': 'failure'}), (2, {'conclusion': 'skipped'}),
                                 (2, {'name': 'other'}), (2, {'run_id': 999}),
                                 (2, {'started_at': '2026-01-01T02:00:00Z'})]:
            with self.subTest(attempt=attempt, changes=changes):
                api, tags = self.partial_rerun()
                api[f'runs/101/attempts/{attempt}/jobs?per_page=100'][1]['jobs'][0].update(changes)
                with self.assertRaisesRegex(ValueError, 'lacks a matching successful'):
                    self.read_candidate(api, tags)

    def test_latest_unsuccessful_run_never_uses_an_older_attempt(self):
        for status, conclusion in [('completed', 'failure'), ('in_progress', None), ('completed', 'cancelled')]:
            with self.subTest(status=status, conclusion=conclusion):
                api, tags = self.partial_rerun()
                api['runs/101'].update(status=status, conclusion=conclusion)
                with self.assertRaisesRegex(ValueError, 'lacks a matching successful'):
                    self.read_candidate(api, tags)

    def test_newer_receipt_supersedes_earlier_even_across_pages(self):
        api, tags = self.partial_rerun()
        api['artifacts?per_page=100'].append({'artifacts': []})
        newest = self.add_receipt(api, 101, 2, '1.10.0', page=2, sdk='2.3.5')
        del api['artifacts/1011/zip']  # The superseded archive must not be read.
        candidate = self.read_candidate(api, tags)
        self.assertEqual((candidate['run_attempt'], candidate['sdk']), ('2', '2.3.5'))
        newest['expired'] = True
        with self.assertRaisesRegex(ValueError, 'lacks a matching successful'):
            self.read_candidate(api, tags)

    def test_wrong_receipt_identity_or_published_source_is_rejected(self):
        for changes, message in [({'run_attempt': '1'}, 'successful release attempt'),
                                 ({'run_id': '999'}, 'successful release attempt'),
                                 ({'repository': 'other/clients'}, 'successful release attempt'),
                                 ({'source': '0' * 40}, 'source disagrees'),
                                 ({'source': 'not-a-sha'}, 'invalid immutable')]:
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, message):
                self.read_candidate(*self.registry_fixture(event='push', **changes))

    def test_wrong_run_identity_or_future_artifact_is_rejected(self):
        for changes in ({'id': 999}, {'run_attempt': 1}):
            with self.subTest(changes=changes):
                api, tags = self.registry_fixture()
                api['runs/101'].update(changes)
                with self.assertRaisesRegex(ValueError, 'identity disagrees'):
                    self.read_candidate(api, tags)

    def test_wrong_release_repository_workflow_or_event_cannot_admit_receipt(self):
        for changes in ({'repository': {'full_name': 'other/clients'}},
                        {'head_repository': {'full_name': 'other/clients'}},
                        {'workflow_id': 100}, {'path': '.github/workflows/other.yml'}, {'event': 'pull_request'}):
            with self.subTest(changes=changes):
                api, tags = self.registry_fixture()
                api['runs/101'].update(changes)
                with self.assertRaisesRegex(ValueError, 'lacks a matching successful'):
                    self.read_candidate(api, tags)

    def test_wrong_artifact_control_head_is_rejected(self):
        api, tags = self.partial_rerun()
        api['artifacts?per_page=100'][1]['artifacts'][0]['workflow_run']['head_sha'] = '0' * 40
        with self.assertRaisesRegex(ValueError, 'head disagrees with artifact'):
            self.read_candidate(api, tags)

    def test_conflicting_dispatch_source_is_rejected(self):
        api, tags = self.registry_fixture()
        api['runs/102'] = dict(api['runs/101'], id=102)
        self.add_receipt(api, 102, 2, '1.10.0', source='2' * 40)
        with self.assertRaisesRegex(ValueError, 'immutable release source'):
            self.read_candidate(api, tags)

    def test_unproven_next_never_falls_back_to_old(self):
        api, tags = self.registry_fixture()
        with self.assertRaisesRegex(ValueError, 'lacks a matching successful'):
            self.read_candidate(api, dict(tags, next='1.11.0'))

    def test_fresh_prewrite_never_overwrites_current_or_newer_latest(self):
        for candidate, current, refuses in [('1.0.1', '1.0.2', True), ('1.0.1', '1.0.1', False),
                                            ('1.9.0', '1.10.0', True)]:
            answers = [{'latest': '1.0.0', 'next': candidate}, {'latest': current, 'next': current}]
            with patch.object(promotion, 'targets', return_value=[('p', candidate)]), \
                 patch.object(promotion, 'view', side_effect=answers), \
                 patch.object(promotion.subprocess, 'run') as write:
                if refuses:
                    with self.assertRaisesRegex(ValueError, 'already current'):
                        promotion.promote(candidate, '2.0.1')
                else:
                    promotion.promote(candidate, '2.0.1')
                write.assert_not_called()

    def test_readback_disagreement_fails_after_single_write(self):
        answers = [{'latest': '1.0.0', 'next': '1.0.1'}, {'latest': '1.0.0', 'next': '1.0.1'},
                   {'latest': '1.0.2', 'next': '1.0.2'}]
        with patch.object(promotion, 'targets', return_value=[('p', '1.0.1')]), \
             patch.object(promotion, 'view', side_effect=answers), \
             patch.object(promotion.subprocess, 'run') as write:
            with self.assertRaisesRegex(RuntimeError, 'readback disagrees'):
                promotion.promote('1.0.1', '2.0.1')
            write.assert_called_once_with(['npm', 'dist-tag', 'add', 'p@1.0.1', 'latest'], check=True)

    def test_monotonic_selection_and_unknown(self):
        for tags, expected in [({'latest': '1.0.0', 'next': '1.0.1'}, True),
                               ({'latest': '1.0.2', 'next': '1.0.2'}, False)]:
            with patch.object(promotion, 'view', return_value=tags):
                self.assertEqual(promotion.eligible([('p', '1.0.1')]), expected)
        with patch.object(promotion, 'view', return_value={'next': '1.0.1'}):
            with self.assertRaises(KeyError):
                promotion.eligible([('p', '1.0.1')])

    def test_superseded_before_write(self):
        with patch.object(promotion, 'eligible', return_value=False), patch.object(promotion.subprocess, 'run') as write:
            with self.assertRaisesRegex(ValueError, 'no writes'):
                promotion.promote('1.0.1', '2.0.1')
            write.assert_not_called()

    def test_cached_readback_then_success_and_timeout(self):
        for converges in (True, False):
            answers = [{'latest': '1.0.0', 'next': '1.0.1'}] * (2 if converges else 14)
            if converges:
                answers += [{'latest': '1.0.1'}]
            with patch.object(promotion, 'targets', return_value=[('p', '1.0.1')]), \
                 patch.object(promotion, 'eligible', return_value=True), \
                 patch.object(promotion, 'view', side_effect=answers), \
                 patch.object(promotion.subprocess, 'run') as write, \
                 patch.object(promotion.time, 'sleep'):
                if converges:
                    promotion.promote('1.0.1', '2.0.1')
                else:
                    with self.assertRaisesRegex(RuntimeError, 'after 60 s'):
                        promotion.promote('1.0.1', '2.0.1')
                write.assert_called_once_with(['npm', 'dist-tag', 'add', 'p@1.0.1', 'latest'], check=True)


class Lag(unittest.TestCase):
    def data(self):
        return {'dist-tags': {'latest': '1.0.0', 'next': '1.0.1'},
                'versions': {'1.0.0': {}, '1.0.1': {}, '1.1.0-rc.1': {}},
                'time': {'1.0.1': '2026-11-01T00:00:00Z'}}

    def test_one_release_and_seven_day_boundaries(self):
        self.assertEqual(monitor.lag(self.data(), datetime(2026, 11, 8, tzinfo=timezone.utc)), (1, 7))
        self.assertGreater(monitor.lag(self.data(), datetime(2026, 11, 9, tzinfo=timezone.utc))[1], 7)

    def test_counts_all_stable_releases_and_oldest_gap(self):
        data = self.data()
        data['dist-tags']['next'] = '1.0.2'
        data['versions']['1.0.2'] = {}
        data['time']['1.0.2'] = '2026-11-07T00:00:00Z'
        self.assertEqual(monitor.lag(data, datetime(2026, 11, 9, tzinfo=timezone.utc)), (2, 8))

    def test_backwards_channel_is_unknown(self):
        data = self.data()
        data['dist-tags'] = {'latest': '1.0.1', 'next': '1.0.0'}
        with self.assertRaisesRegex(ValueError, 'inconsistent'):
            monitor.lag(data, datetime.now(timezone.utc))

    def test_unknown_is_not_zero(self):
        for field in ('dist-tags', 'versions', 'time'):
            data = self.data()
            del data[field]
            with self.assertRaises(KeyError):
                monitor.lag(data, datetime.now(timezone.utc))


class Smoke(unittest.TestCase):
    def test_actual_script_positive_and_negative_consumers(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'package.json').write_text('{"private":true}')
            binary = root / 'node_modules/.bin/sylphx'
            binary.parent.mkdir(parents=True)
            binary.write_text('''#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:] == ['--version']: print('sylphx ' + os.environ.get('ACTUAL_VERSION', '1.2.3'))
elif 'whoami' in sys.argv:
 print(os.environ.get('CLI_ERROR', 'error: UNAUTHENTICATED (401): missing_authorization'), file=sys.stderr)
 sys.exit(1)
else: print(json.dumps({'info': {'title': 'Sylphx API'}, 'paths': {'/v1/whoami': {}}, 'description': 'x' * (2 * 1024 * 1024)}))
''')
            binary.chmod(0o755)
            sdk = root / 'node_modules/@sylphx/sdk'
            sdk.mkdir(parents=True)
            (sdk / 'package.json').write_text(json.dumps({'version': '2.3.4', 'exports': {'.': './index.cjs'}}))
            (sdk / 'index.cjs').write_text('''class SylphxError extends Error { constructor(){super(); this.status=401; this.code='UNAUTHENTICATED'} }
module.exports={SylphxError,Sylphx: class { access={whoami:async()=>{if(!process.env.ACCEPT_ANONYMOUS) throw new SylphxError()}} }}
''')
            env = {**os.environ, 'CLI_VERSION': '1.2.3', 'SDK_VERSION': '2.3.4'}
            for extra, passes in [({}, True), ({'ACTUAL_VERSION': '1.2.2'}, False),
                                   ({'CLI_ERROR': 'not signed in'}, False), ({'ACCEPT_ANONYMOUS': '1'}, False)]:
                result = subprocess.run(['node', str(HERE.resolve() / 'production-smoke.mjs')], cwd=root,
                                        env={**env, **extra}, capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode == 0, passes, result.stdout + result.stderr)


if __name__ == '__main__':
    unittest.main()
