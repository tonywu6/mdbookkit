Pull request: #39

Test that build succeeds under [build dir layout v2][build-dir-v2], which was stabilized
in Rust [1.100]. In particular, test that the rustdoc [`-L`] and [`--extern`] flags are
correctly specified, such that rustdoc does not exit with an error.

The `-L` flag tells rustc (and rustdoc) where to look for dependencies. With the old
build dir layout, values to this flag were straightforward: Cargo placed all built
libraries in `target/<profile>/deps` (or `target/<target>/<profile>/deps` if `--target`
is supplied), so specifying the `deps` dir was sufficient.

With layout v2, Cargo sorts artifacts from each crate into separate directories, whose
paths look something like `target/<profile>/build/<package>/<hash>/out`. This means that
`-L` must be repeated for each `out` dir. If the flags are underspecified for any
reason, for example, if the builder ignores some `<package>/<hash>` combo, then rustdoc
could fail during dependency resolution.

Previously, the builder grouped artifacts by crate names, resulting in at most one
artifact of each crate given to rustdoc. Under this refactor, it no longer deduplicates
them except by repeated full paths. The set of `-L` flags may actually include
irrelevant dependencies, but overspecifying appears harmless.

`<hash>` uniquely identifies the "build configuration" of an artifact, which can differ
due to many aspects:

- If multiple versions of a crate are in the dependency graph, each gets a unique hash.

- If multiple crates depend on a shared dependency but with different feature flags, the
  shared dependency _may_ produce multiple artifacts. This usually doesn't happen thanks
  to feature unification, but unification [doesn't always
  happen][feature-unification-exceptions], for example:

- If a crate is a dependency of both a proc macro and a normal crate, and each dependent
  enables different features, then the dependency compiles to two versions.

This test case extends [`build_dir_v2_duplicate_deps`](../build_dir_v2_duplicate_deps)
to cover cases other than a crate having multiple versions in the dependency graph.

In this workspace, the crates and their relationships are as follows:

```
sims4

sims4-ep04 (proc-macro)
└── sims4 (features = ["neighborhood"])

sims4-sp14
├── sims4 (features = ["create-a-sim"])
└── sims4-ep04 (proc-macro)
    └── sims4
```

In this case, `sims4-ep04` being a proc macro and enabling a different set of `sims4`
features than `sims4-sp14` results in Cargo compiling two versions of `sims4`. This is
inspectable via `cargo tree -d`:

```
> cargo tree -d
sims4 v0.1.0
└── sims4-sp14 v0.1.0

sims4 v0.1.0
└── sims4-ep04 v0.1.0 (proc-macro)
    └── sims4-sp14 v0.1.0
```

Notably, for the bug to be symptomatic, that is, for rustdoc to visibly fail due to
missing `-L` flags, it must have _both_ attempted to look for the missing dependencies
_and_ decided that a resolution failure warranted a compilation failure. This means the
input to rustdoc must mention the (unresolvable) dependencies as Rust code. Under the
current APIs, this could only happen via the `build.preludes` option:

```toml
[preprocessor.rustdoc-links]
build.preludes = ["sims4_sp14::*"]
```

Only mentioning dependencies in doc links without injecting them as preludes causes
rustdoc to silently skip the unresolvable links without erroring.

This case was discovered thanks to
[lithostruct/biparse](https://github.com/lithostruct/biparse/tree/ad741fb347053d8ab13fc760eaa039238fb5dce7/guide).

<!-- prettier-ignore-start -->
[`-L`]: https://doc.rust-lang.org/rustdoc/command-line-arguments.html#-l--library-path-where-to-look-for-dependencies
[`--extern`]: https://doc.rust-lang.org/rustdoc/command-line-arguments.html#--extern-specify-a-dependencys-location
[build-dir-v2]: https://github.com/rust-lang/cargo/issues/15010
[build-dir-v1]: https://blog.rust-lang.org/2026/03/13/call-for-testing-build-dir-layout-v2/#what-is-changing
[1.100]: https://blog.rust-lang.org/2026/11/12/Rust-1.100.0/#reducing-cargo-cache-collisions
[feature-unification-exceptions]: https://doc.rust-lang.org/cargo/reference/features.html#feature-resolver-version-2
<!-- prettier-ignore-end -->
