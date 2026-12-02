Done: 2026-12-02

# The kernel built once in CI

A release rebuilt the guest's kernel from scratch whenever main had no cache of it: images, which builds and caches the kernel, runs only for a release PR, a release commit and a manual run, and a PR's cache is seen by no other run, so main got its kernel cache only from a release commit, and v0.1.0's PR and commit each spent 6m47s in `make kernel` of their 7m14s images. Done when a run restores the kernel whenever its inputs (version, config, patches, build script) haven't changed, and a changed kernel is built once, then restored by main, by PRs and by releases.

## Decisions

- A `kernel` job on every run, PRs and pushes to main alike: it only looks the cache up (`lookup-only`), and builds and saves the kernel on a miss. A push to main that changes the kernel builds it into main's cache, which every later PR and release restores; a PR that changes the kernel builds it too, in its own cache, so a broken patch fails the PR, not the release.
- images keeps its own restore and its build on a miss, and doesn't wait for the job: a release with an unchanged kernel stays as fast as v0.1.1's. A release PR or commit that itself changes the kernel, or a manual run on a new kernel, builds it in both jobs at once: more runner time, no more wall time.
- The key stays as it was: `scripts/build-guest.sh` holds the kernel's and Alpine's versions, so a new version, config, patch or script builds once.
- Where `make kernel`'s 6m47s goes, on ubuntu-24.04-arm (4 vCPUs, 16 GB): Alpine's packages 3 s, the sources 2 s to download and 14 s to unpack, the patches and the config 20 s, the build 356 s. Nothing but the build is worth cutting: `-j8` built in 423 s, the `.tar.gz` took 82 s to download and unpacks 5–8 s faster. ccache cuts a build of the same sources to 22 s (57 MB of cache) after a first build of 559 s; it would pay only on a kernel PR and on the push to main after it, for a second cache and changes to the build script, so it isn't done.
- Nothing for vladkens/actions: the kernel and images jobs are lodka's own.

## Tasks

- [x] 1. Where `make kernel`'s minutes go on CI's runner: download, unpacking, config, the build; ccache, more jobs.
- [x] 2. A kernel job on every run: a lookup on a hit, the build on a miss, so pushes to main fill main's cache.
- [x] 3. CI runs: a hit against main's cache in this PR, a miss built once and then restored.

## Checks

- `make check`, `make test`.
- CI runs with their timings: this PR's; a branch whose kernel inputs changed, pushed twice, then run by hand.

## Result

In this PR's run the kernel job found main's cache in 6 s and downloaded nothing, and the lookup renewed the cache's last use, so a week with no runs is what it takes for GitHub to drop it. A branch standing in for main, with a changed kernel config: its first push built the kernel in the job in 6m01s and saved it; its second push found it in 4 s; a manual run, which builds the archive as a release does, found it in 5 s, and images restored the kernel instead of building it: images 32 s, the whole run 1m31s, against images 7m14s and 8m46s for v0.1.0's release commit. The branch and its cache are deleted.
