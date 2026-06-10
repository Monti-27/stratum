import argparse
import json
import subprocess
import sys
import time
from pathlib import Path

DEPTH = 20


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Answer every Locus task with a Stratum index and compare with the rankings Locus recorded."
    )
    parser.add_argument("--stratum", type=Path, required=True, help="path to the stratum binary")
    parser.add_argument("--index", type=Path, required=True)
    parser.add_argument("--tasks", type=Path, required=True, help="a Locus data/tasks/<repo>.jsonl file")
    parser.add_argument("--results", type=Path, required=True, help="a Locus results/<repo>/bm25-file.jsonl file")
    args = parser.parse_args()

    tasks = [json.loads(line) for line in args.tasks.read_text().splitlines() if line.strip()]
    recorded = {}
    for line in args.results.read_text().splitlines():
        if line.strip():
            row = json.loads(line)
            recorded[row["task"]] = row["top"][:DEPTH]

    tasks = [task for task in tasks if task["id"] in recorded]
    requests = "\n".join(
        json.dumps({"at": task["base_commit"], "query": f"{task['title']}\n\n{task['body']}".strip()})
        for task in tasks
    )

    started = time.perf_counter()
    answers = subprocess.run(
        [str(args.stratum), "batch", str(args.index), "-k", str(DEPTH)],
        input=requests,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    seconds = time.perf_counter() - started

    different = [
        task["id"] for task, answer in zip(tasks, answers, strict=True) if json.loads(answer) != recorded[task["id"]]
    ]
    print(f"{len(tasks)} tasks, {len(tasks) - len(different)} identical top-{DEPTH} rankings, {seconds:.1f}s")
    for task in different[:10]:
        print(f"  differs: {task}")
    return 1 if different else 0


if __name__ == "__main__":
    sys.exit(main())
