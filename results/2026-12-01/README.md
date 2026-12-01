# Remap results — 2026-12-01

Vector [0.61.0][baseline] and the [December 1 nightly][nightly] (`0.64.0-dev`,
`c8cb560`) ran on the same AWS `c5.4xlarge` with an Intel Xeon Platinum 8275CL,
Ubuntu 22.04.5, and SMT disabled. Both builds used two Vector workers.

| Workload | Measured input | Pairs | 0.61.0 median | Nightly median | Change in elapsed time |
| --- | ---: | ---: | ---: | ---: | ---: |
| Large VRL, 1,000-event source chunk | 100,000 records / 18.7 MB | 5 | 0.681 s | 0.110 s | −83.8% |
| Large VRL, 8-event source chunk | 100,000 records / 18.7 MB | 5 | 8.472 s | 0.237 s | −97.2% |
| Apache regex → TCP | 1,000,000 records / 187 MB | 5 | 4.771 s | 4.894 s | +2.6% |
| Klog, one Remap stage | 1,000,000 input lines | 10 | 6.314 s | 6.221 s | −1.5% |
| Klog, two Remap stages | 1,000,000 input lines | 10 | 6.837 s | 6.702 s | −2.0% |

The large VRL workload exercises a short path through a large compiled program.
It completed 6.2× faster with the 1,000-event source chunk setting and 35.7×
faster with the 8-event setting. Both versions ran on the same host. The
comparison includes all changes between the two builds.

All TCP trials verified exact delivery. The regex trials passed headroom and
batching checks. The klog timing ranges overlapped, and separate full-fixture
checks verified a million output records per build and pipeline.

[Results and receipt hashes](results.json) · [Shared environment](environment.json)

## Recreate the large VRL profile

Build `vth` from harness commit `d723b8c7f2afbe4c3f055173a60672c76e644f14`
with Rust 1.94.0 and `--locked --release`. From the harness checkout, generate
the profile from the TCP template at that commit:

```sh
profile_root=$(mktemp -d)
python3 - "$profile_root" <<'PY'
from pathlib import Path
import hashlib
import subprocess
import sys

root = Path(sys.argv[1])
(root / 'ansible').mkdir()
case = root / 'cases/tcp_to_tcp_performance'
case.mkdir(parents=True)
template = subprocess.check_output([
    'git', 'show',
    'd723b8c7f2afbe4c3f055173a60672c76e644f14:cases/tcp_to_tcp_performance/vector.yaml',
], text=True)
assignments = ''.join(f'        .field_{i % 256} = "value"\n' for i in range(256 * 61))
program = (
    'transforms:\n  work:\n    inputs: [in]\n    type: remap\n    source: |-\n'
    '      if .branch == true {\n' + assignments + '      }\n      .processed = true\n'
)
config = template.replace('inputs: ["in"]', 'inputs: ["work"]').replace(
    '\nsinks:', '\n' + program + '\nsinks:')
assert hashlib.sha256(config.encode()).hexdigest() == (
    '1bcc243aa9a5f02d057794a4d59b599dde9635fca86ab3369fb454e6d6bf5836')
(case / 'vector.yaml').write_text(config)
PY
```

Run `vth --no-dotenv --root "$profile_root" check tcp_to_tcp_performance` with
`--events 100000 --seed 7 --subject-cpus 6,7 --vector-bin /path/to/vector` and a
fresh `--output` directory for each trial. Set `VECTOR_CHUNK_SIZE_EVENTS` to
`1000` or `8`, and pin the harness to CPUs 2–3 with `taskset --cpu-list 2,3`.
The result records include the input hashes and measured settings.

[baseline]: https://github.com/vectordotdev/vector/releases/tag/v0.61.0
[nightly]: https://github.com/vectordotdev/vector/actions/runs/46581427526
