# Demo recording

`../assets/demo.gif` shows a real end-to-end run against the
[`prloom-demo`](https://github.com/LWWZH/prloom-demo) sandbox: PR #1
starts with failing CI, the operator presses `r`, a worker fixes
`multiply()` in an isolated worktree and pushes to the PR branch, CI
goes green, and the episode settles to *Waiting Merge*.

The recording was made with [vhs](https://github.com/charmbracelet/vhs)
inside a throwaway Ubuntu Docker container. Instead of a real agent
subscription, a stub `opencode` script (`stubbin/opencode`) plays the
agent: it detects `--version` probes, applies the one-line fix PR #1
needs, runs the sandbox tests, and exits — so the recording is fully
deterministic. Everything else is the real Prloom binary talking to
real GitHub.

## Re-record

Prerequisites: Docker, and a `gh` login on the host (the recording
container borrows that token — treat it as a secret; never commit it).

```bash
# 1. Put your host gh token in the work dir (gitignored scratch space),
#    then run the container setup (installs vhs/gh/prloom, clones the
#    sandbox, records with demo.tape):
gh auth token > host-token.txt        # keep this file out of git!
docker run --rm -v "$PWD:/work" ubuntu:24.04 bash /work/setup-run.sh

# 2. Convert to the published GIF (2.2x speedup trims the CI wait):
ffmpeg -i demo.mp4 -vf "trim=end=111,setpts=PTS/2.2,fps=12,scale=1000:-1:flags=lanczos,palettegen" palette.png
ffmpeg -i demo.mp4 -i palette.png -filter_complex "trim=end=111,setpts=PTS/2.2,fps=12,scale=1000:-1:flags=lanczos[x];[x][1:v]paletteuse" demo.gif

# 3. Reset the sandbox PR #1 branch to its broken recorded SHA
#    (see the table in the prloom-demo README) and confirm CI fails again:
git push origin <recorded-sha>:refs/heads/demo/failing-ci --force
```

Notes:

- In the tape, `j` selects PR #1 (the Dashboard orders the conflicting
  PR #3 first). If the sandbox PR set changes, adjust the selection
  keys and the stub's fix target together.
- The stub only knows how to fix PR #1's `multiply()`; re-point it
  if the sandbox scenario changes.
- Delete `host-token.txt` when done.
