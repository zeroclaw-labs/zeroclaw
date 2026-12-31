"""Offline controls for completed and failed skill-trigger trials."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPTS_ROOT = Path(__file__).resolve().parents[1]


class TriggerEvidenceTests(unittest.TestCase):
    def test_cli_distinguishes_completed_negative_and_execution_errors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".agents" / "skills").mkdir(parents=True)
            nested = root / "nested"
            nested.mkdir()
            cli = root / "claude"
            cli.write_text("""#!/bin/sh
[ -d .agents/skills ] || exit 9
case "$2" in
  healthy) echo '{"type":"result","subtype":"success","is_error":false}' ;;
  stream_positive)
    for path in .claude/commands/*.md; do name=${path##*/}; done
    printf '{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Read","input":{"file_path":"%s"}}}}\\n' "$path"
    echo '{"type":"stream_event","event":{"type":"content_block_stop"}}'
    ;;
  positive)
    for path in .claude/commands/*.md; do name=${path##*/}; done
    printf '{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"%s"}}]}}\\n' "${name%.md}"
    ;;
  refused) exit 7 ;;
  unfinished) echo '{"type":"stream_event","event":{"type":"message_stop"}}' ;;
  api_error) echo '{"type":"result","subtype":"error_during_execution","is_error":true}' ;;
  late_error) echo '{"type":"result","subtype":"success","is_error":false}'; exit 7 ;;
  timeout) exec sleep 3 ;;
esac
""")
            cli.chmod(0o755)
            queries = {name: name in ("positive","stream_positive") for name in (
                "healthy", "positive", "stream_positive", "refused", "unfinished", "api_error", "late_error", "timeout"
            )}
            cases = root / "cases.json"
            cases.write_text(json.dumps([{"query": q, "should_trigger": expected}
                                         for q, expected in queries.items()]))
            proc = subprocess.run(
                [sys.executable, "-m", "scripts.run_eval", "--skill-path", str(SCRIPTS_ROOT),
                 "--eval-set", str(cases), "--runs-per-query", "1", "--num-workers", "1",
                 "--timeout", "1"],
                cwd=nested, env={**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"],
                               "PYTHONPATH": str(SCRIPTS_ROOT)},
                capture_output=True, text=True, timeout=20,
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            report = json.loads(proc.stdout)
            self.assertEqual(report["summary"], {"total": 8, "passed": 3, "failed": 0, "errored": 5})
            for row in report["results"]:
                if row["query"] in ("healthy", "positive", "stream_positive"):
                    self.assertIs(row["pass"], True)
                    self.assertEqual(row["valid_runs"], 1)
                else:
                    self.assertIsNone(row["pass"])
                    self.assertIsNone(row["trigger_rate"])
                    self.assertEqual(row["valid_runs"], 0)
                    self.assertEqual(len(row["execution_errors"]), 1)


if __name__ == "__main__":
    unittest.main()
