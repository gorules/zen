import json
import os
import re
import shutil
import sys

result_path, out_dir, run_id, found_on = sys.argv[1:5]
result = json.load(open(result_path))
order = {"critical": 0, "high": 1, "medium": 2, "low": 3}

os.makedirs(f"{out_dir}/findings", exist_ok=True)
os.makedirs(f"{out_dir}/cases", exist_ok=True)
os.makedirs(f"{out_dir}/hunts", exist_ok=True)
json.dump(result, open(f"{out_dir}/hunts/{run_id}.json", "w"), indent=2)

confirmed = [v for v in result["verdicts"] if v["verdict"] == "confirmed"]
clusters = {}
for verdict in confirmed:
    clusters.setdefault(verdict["cluster"] or verdict["id"], []).append(verdict)

written = []
for cluster, members in clusters.items():
    members.sort(key=lambda v: order.get(v["severity"], 9))
    lead = members[0]
    slug = re.sub(r"[^a-z0-9-]+", "-", lead["id"].lower()).strip("-")
    case = None
    case_file = ""
    if lead["case_file"] and os.path.exists(lead["case_file"]):
        target = f"{out_dir}/cases/{slug}{os.path.splitext(lead['case_file'])[1] or '.json'}"
        shutil.copyfile(lead["case_file"], target)
        case_file = os.path.relpath(target, out_dir)
        try:
            case = json.load(open(target))
        except ValueError:
            case = open(target).read()
    modes = sorted({m for v in members for m in v["modes"]})
    finding = {
        "id": slug,
        "title": lead["title"],
        "area": lead["area"],
        "severity": lead["severity"],
        "severity_rationale": lead["severity_rationale"],
        "v1_bug": lead["v1_bug"],
        "cluster": cluster,
        "modes": modes,
        "input": lead["input"],
        "v1": lead["v1"],
        "v2": lead["v2"],
        "repro": lead["repro"].replace(lead["case_file"], case_file) if case_file else lead["repro"],
        "root_cause": lead["root_cause"],
        "reason": lead["reason"],
        "also": [{"id": v["id"], "title": v["title"], "area": v["area"], "modes": v["modes"]} for v in members[1:]],
        "case": case,
        "case_file": case_file,
        "found": found_on,
        "hunt": run_id,
    }
    json.dump(finding, open(f"{out_dir}/findings/{slug}.json", "w"), indent=2)
    written.append((finding["severity"], slug, finding["title"], len(members)))

for severity, slug, title, count in sorted(written, key=lambda w: order.get(w[0], 9)):
    print(f"{severity:9} {slug:48} x{count}  {title}")
print(f"{len(written)} findings from {len(confirmed)} confirmed of {len(result['verdicts'])} verdicts")
