# QUICKSTART

The harness drafts, proves, runs, and reports on optimization labs. Four commands
carry a person: `setup`, `start`, `run`, and `status`. Every lab command takes the
lab as its first positional argument and reads the spec from the lab, so there is
no `--spec` and no `--lab` to remember.

Prepare the sandbox user and its offline firewall rule once, as administrator:

```sh
harness setup
```

Draft a lab for your request and prove the draft on your repository. The drafting
agent writes `spec.json` and `task.md` into the output directory, the harness
measures the base, and the gate must pass on the base and refuse a mutant.
`--agent <file>` chooses the drafting agent: a JSON file holding the command to
run, the same shape as a proposer of a spec. When the output directory already
holds `spec.json` and `task.md`, start reuses that draft and never launches the
agent. Pass `--approve` to open the generation as soon as the proof holds:

```sh
harness start --subject subject --request request.txt --out lab --approve
```

Run the loop: the harness proposes candidates with the worker agent, measures each
one, and stops on a stop rule. Watch the state of the lab at any time:

```sh
harness run lab --runs 1
harness status lab
```

When a generation closes, `harness status lab` says so, and the lab holds its
state summary (`state.json`, the same document `status` prints), its events,
its candidates, and the archive of the closed generation.

When the generation closed with a keep at its frontier, land that keep on your
repository with `promote`: run `harness promote lab --subject subject --approve`
from the directory that holds the lab. The keep is measured once more before it
merges, and an optimize generation lands only with your approval. A generation
that closed without a keep has nothing to land, and `promote` refuses it and
says so.
