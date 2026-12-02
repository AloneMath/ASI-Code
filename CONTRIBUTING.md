# Contributing

Thanks for contributing to ASI Code.

## Development Setup

1. Install Rust stable toolchain.
2. On Windows, install Visual Studio Build Tools with the **Desktop development with C++** workload, **MSVC v143 x64/x86 build tools**, and a Windows SDK.
3. Clone the repository.
4. On Windows PowerShell, initialize the MSVC environment before running Cargo commands:

```powershell
. .\scripts\windows\initialize_msvc_environment.ps1
Initialize-MsvcEnvironment
```

5. Build and run checks:

```powershell
cargo check --release
cargo test --release
```

## Pull Request Guidelines

1. Keep changes focused and small.
2. Include tests for behavior changes when possible.
3. Update docs/README when CLI behavior changes.
4. Ensure CI passes before requesting review.

## Commit and Branching

- Use clear commit messages with a short scope.
- Prefer feature branches and open PRs against `main`.

## Bug Reports and Ideas

- Use GitHub Issues for reproducible bugs.
- Use GitHub Discussions for product feedback and ideas.

## Security

Do not open public issues for security vulnerabilities.
Follow the private reporting process in [SECURITY.md](SECURITY.md).
