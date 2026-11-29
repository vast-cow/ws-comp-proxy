# Releasing

Run the **Release** workflow manually on the repository's default branch. It fetches Git tags and increments the patch of the numerically highest stable `vMAJOR.MINOR.PATCH` tag. The first release is `v0.0.1`. Prerelease, build metadata, malformed, and unrelated tags do not participate.

The workflow runs rustfmt, Clippy, Rust tests, and versioning tests before the six native release builds. The build matrix uses the same dependency lockfile and release version across platforms. It verifies the version reported by each executable and checks the Linux ELF files for dynamic dependencies. Local source builds use Cargo's package version by default. The release workflow supplies the version from its tag plan.

After all builds succeed, the publisher packages the executables and generates `SHA256SUMS`. It pushes an annotated tag and creates a draft GitHub Release with generated notes. It publishes only after verifying the seven uploaded files against their local SHA-256 digests. The publisher uses the built-in workflow token with repository contents write permission. Other jobs have read access.

Release runs are serialized. If publication fails after the tag is pushed, rerun the same workflow. The tag annotation identifies its original run, so that run can resume its draft and reconcile uploaded assets. A completed release is left intact. If build artifacts have expired, rerun all jobs in that run to regenerate them.
