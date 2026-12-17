Pull request: #39

Test that the rustdoc [`-L`] and [`--extern`] flags are correctly specified when there
are multiple versions of a crate in the dependency graph.

It used to be that the builder would deduplicate dependencies by crate names before
constructing the `rustdoc` command, resulting in only one version of each crate being
specified. This could cause `rustdoc` to fail to resolve all dependencies and exit with
an error.

In this test case, the dependency graph has 2 versions of `hashbrown`.

```
> cargo tree
build_dir_v2_duplicate_deps v0.1.0
├── hashbrown v0.17.2               // not passing this causes rustdoc to error
│   ├── allocator-api2 v0.2.22
│   ├── equivalent v1.0.3
│   └── foldhash v0.2.0
└── rowan v0.17.0
    ├── countme v3.0.1
    ├── hashbrown v0.14.5           // duplicate version
    ├── memoffset v0.9.1
    │   [build-dependencies]
    │   └── autocfg v1.5.2
    ├── rustc-hash v1.1.0
    └── text-size v1.1.1
```

This became noticeable with the switch to [build dir layout v2][build-dir-v2]
(stabilized in [1.100]). Before then, artifacts were output in a flat layout per build
target, so only one `-L` flag was needed for each target. With layout v2, `-L` flags
have to be specified for each crate version (for each build hash, to be precise).

(The [`cargo_customize`](../cargo_customize) test did attempt to cover the new layout
with `-Z build-dir-new-layout`, but it did not cover duplicate dependencies.)

This test case has been adapted from
<https://github.com/lithostruct/mdbookkit_issue_reproduction>.

<!-- prettier-ignore-start -->
[`-L`]: https://doc.rust-lang.org/rustdoc/command-line-arguments.html#-l--library-path-where-to-look-for-dependencies
[`--extern`]: https://doc.rust-lang.org/rustdoc/command-line-arguments.html#--extern-specify-a-dependencys-location
[build-dir-v2]: https://github.com/rust-lang/cargo/issues/15010
[1.100]: https://blog.rust-lang.org/2026/11/12/Rust-1.100.0/#reducing-cargo-cache-collisions
<!-- prettier-ignore-end -->
