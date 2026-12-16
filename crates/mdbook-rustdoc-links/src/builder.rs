use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::{Debug, Write as _},
    io::{BufRead, BufReader, Write as _},
    path::Path,
    process::{self, Command},
    sync::Arc,
    thread::JoinHandle,
};

use anyhow::{Context, Result, anyhow, bail};
use cargo_metadata::{
    PackageId,
    camino::{Utf8Path, Utf8PathBuf},
    diagnostic::{Diagnostic, DiagnosticLevel},
};
use tap::{Pipe, Tap, TapFallible};
use tempfile::TempDir;
use tracing::{Level, debug, info, info_span, instrument, trace, warn};

use mdbookkit::{
    doc_link, emit_debug, emit_error, emit_warning,
    env::is_logging,
    error::{ExpectFmt, WithDebugContext},
    level_enabled,
    subprocess::{CommandUtil, Subprocess, SubprocessResult},
    ticker, ticker_event, with_bug_report,
};

use crate::{
    diagnostics::DiagnosticNotes,
    options::{
        BuildConfigResolved, BuildOptions, Builder, PackageSelector, PackageSpec, WorkspaceMember,
    },
    subprocess::CommandRunnerUtil,
    tracker::LinkTracker,
    with_notes,
};

pub fn build_docs(options: BuildConfigResolved, tracker: &mut LinkTracker) -> Result<(), ()> {
    let BuildConfigResolved {
        manifest_dir,
        builders,
    } = options;

    let mut counter = BuildCounter::new(builders.len());

    for (build_id, builder) in builders.into_iter().enumerate() {
        let build_id = build_id + 1;

        counter.prebuild(build_id, &builder);

        let result = info_span!("build", instance = build_id)
            .in_scope(|| run_builder(&manifest_dir, builder, tracker));

        counter.postbuild(build_id, result);
    }

    counter.finish().or_else(emit_error!())
}

fn run_builder(
    manifest_dir: &Path,
    builder: Builder,
    tracker: &mut LinkTracker<'_>,
) -> Result<(), ()> {
    tracker.notes().mark_option_specified(&builder);

    let BuildOptions {
        ref features,
        ref cargo,
        docs_rs,
        ..
    } = builder.options;

    let ticker = ticker!(Level::INFO, "prepare", "preparing");
    ticker_event!(&ticker, Level::INFO, "cargo metadata");

    let metadata = cargo
        .command("metadata")
        .options("--format-version", ["1"])
        .options("--features", features.list())
        .flag("--all-features", features.all_features())
        .flag("--no-default-features", features.no_default_features())
        .current_dir(manifest_dir)
        .run()
        .into_cargo_metadata()
        .context("failed to learn about the workspace via cargo")
        .or_else(with_notes!(emit_warning, tracker.notes()))?;

    let packages = {
        ticker_event!(&ticker, Level::INFO, "resolving packages");
        resolve_packages(&metadata, &builder.options, manifest_dir, tracker.notes())?
    };

    let mut builder = builder;
    if docs_rs == Some(true) {
        load_docs_rs_options(&mut builder, &metadata, &packages)
            .context("failed to inherit docs.rs options")
            .or_else(emit_warning!())?;
    }

    debug!("resolved options: {builder:#?}");
    debug!("resolved packages: {packages:#?}");

    let Builder { targets, options } = builder;
    let BuildOptions {
        packages: _,
        preludes,
        features,
        rustc_args,
        rustdoc_args,
        cargo,
        docs_rs: _,
    } = options;

    let preludes = if let Some(preludes) = preludes {
        (tracker.notes())
            .mark_preludes_not_derived_because("the `build.preludes` option has been specified");
        preludes
    } else {
        if let Some(lib) = resolve_prelude(tracker, &metadata, &packages) {
            tracker.notes().mark_preludes_derived(vec![lib])
        } else {
            vec![]
        }
    };

    debug!("resolved preludes: {preludes:#?}");

    let rustflags = if !rustc_args.is_empty() {
        Some(into_cargo_config("build.rustflags", rustc_args))
    } else {
        None
    };

    let rustdocflags = if !rustdoc_args.is_empty() {
        Some(into_cargo_config(
            "build.rustdocflags",
            rustdoc_args.clone(),
        ))
    } else {
        None
    };

    let path_mapper = if cargo.runner.is_undefined() {
        PathMapper::new(&metadata, None)
    } else {
        ticker_event!(&ticker, Level::INFO, "cargo metadata");
        let build_metadata = cargo
            .command("metadata")
            .options("--format-version", ["1"])
            .runner(&cargo.runner)
            .current_dir(manifest_dir)
            .run()
            .into_cargo_metadata()
            .context("could not determine the workspace layout via cargo")
            .or_else(with_notes!(emit_warning, tracker.notes()))?;
        PathMapper::new(&metadata, Some(&build_metadata))
    };

    debug!("resolved path mappings: {path_mapper:#?}");
    drop(ticker);

    let mut artifacts = CargoRecorder::new(path_mapper);

    let proc = cargo
        .command("doc")
        .options("--message-format", ["json"])
        .options("--target", &targets)
        .flag("--no-deps", !packages.is_empty())
        .options("--package", packages.to_args())
        .options("--features", features.list())
        .flag("--all-features", features.all_features())
        .flag("--no-default-features", features.no_default_features())
        .options("--config", &rustflags)
        .options("--config", &rustdocflags)
        .options("--config", artifacts.term.cargo_options)
        .runner(&cargo.runner)
        .current_dir(manifest_dir)
        .run();

    artifacts
        .record(proc, ticker!(Level::INFO, "cargo-doc", "cargo doc"))
        .context("`cargo doc` did not succeed")
        .or_else(with_notes!(emit_warning, tracker.notes()))?;

    let proc = cargo
        .command("check")
        .options("--message-format", ["json"])
        .options("--target", &targets)
        .options("--package", packages.to_args())
        .options("--features", features.list())
        .flag("--all-features", features.all_features())
        .flag("--no-default-features", features.no_default_features())
        .options("--config", &rustflags)
        .options("--config", &rustdocflags)
        .options("--config", artifacts.term.cargo_options)
        .runner(&cargo.runner)
        .current_dir(manifest_dir)
        .run();

    artifacts
        .record(proc, ticker!(Level::INFO, "cargo-check", "cargo check"))
        .context("`cargo check` did not succeed")
        .or_else(with_notes!(emit_warning, tracker.notes()))?;

    trace!("{:#?}", artifacts.debug(&metadata));

    for target in artifacts.targets(&targets) {
        let Some(docstring) = tracker.rustdoc_input() else {
            break;
        };

        let _ticker = if let Some(target) = target.as_deref() {
            ticker!(Level::INFO, "rustdoc", "rustdoc [{target}]")
        } else {
            ticker!(Level::INFO, "rustdoc", "rustdoc")
        };

        let tempdir = TempDir::new_in(&metadata.target_directory)
            .context("failed to create temporary directory for doc artifacts")
            .or_else(emit_warning!())?;

        let mut rustdoc = Command::new("rustdoc")
            .values(cargo.toolchain())
            .options("--target", target.as_deref())
            .options("--out-dir", [tempdir.path()])
            .options("--edition", ["2024"])
            .options("--crate-type", ["lib"])
            .options("--error-format", ["json"])
            .values(["-"]);

        rustdoc.args(&rustdoc_args);

        let mut library_paths = HashSet::new();
        let mut packages = HashMap::new();

        let mut temp_crate = 0;
        macro_rules! temp_crate {
            () => {
                format!("temporary_crate_{temp_crate}")
            };
        }

        for Artifacts {
            package_id,
            crate_name,
            lib,
            doc,
        } in artifacts.files(&target)
        {
            packages.insert(crate_name, &metadata[package_id]);

            if crate_name == temp_crate!() {
                temp_crate += 1;
            }

            if let Some(dir) = lib.parent()
                && !library_paths.contains(dir)
            {
                library_paths.insert(dir.to_owned());
            }

            if let Some(doc) = doc.as_ref().and_then(|dir| dir.parent()) {
                // very important: rustc crate name != cargo package name

                symlink_dir_all(doc, tempdir.path().join(crate_name))
                    .with_path_debug(doc.as_std_path())
                    .context("failed to locate doc artifacts expected at:")
                    .or_else(emit_warning!())
                    .ok();

                rustdoc.arg("--extern").arg(format!("{crate_name}={lib}"));
            }
        }

        for path in library_paths {
            rustdoc.arg("-L").arg(format!("dependency={path}"));
        }

        let mut rustdoc = rustdoc
            .options("--crate-name", [temp_crate!()])
            .runner(&cargo.runner)
            .current_dir(manifest_dir)
            .run();

        {
            let mut input = String::new();

            macro_rules! write_to {
                ( $stdin:ident, $fmt:literal ) => {
                    writeln!($stdin, $fmt)
                        .context("failed to pass input to `rustdoc`")
                        .or_else(emit_warning!())
                        .ok();
                    if level_enabled!(Level::DEBUG) {
                        writeln!(&mut input, $fmt).unwrap();
                    }
                };
            }

            let mut stdin = rustdoc.stdin().or_else(emit_warning!())?;

            write_to!(stdin, "{docstring}");

            for prelude in preludes.iter() {
                write_to!(stdin, "use {prelude};");
            }

            debug!("rustdoc input:\n{input}\n");
        }

        let result = rustdoc
            .result()
            .context("`rustdoc` did not succeed")
            .or_else(with_notes!(emit_warning, tracker.notes()))?;

        let stderr = String::from_utf8_lossy(&result.output.stderr)
            .lines()
            .filter_map(|line| {
                serde_json::from_str::<Diagnostic>(line)
                    .with_debug(line, "line")
                    .context("could not parse line as diagnostic")
                    .or_else(emit_debug!())
                    .ok()
            })
            .collect::<Vec<_>>();

        let status = if let Some(status) = result.status() {
            Some(status)
        } else if stderr
            .iter()
            .any(|diag| diag.level == DiagnosticLevel::Error)
        {
            (result.repr.as_context())
                .context("rustdoc finished with errors")
                .pipe(Some)
        } else {
            None
        };

        if let Some(status) = status {
            let stderr = print_rustc_json(&stderr);
            let stderr = stderr.trim_end();
            let stderr = if stderr.is_empty() { "(empty)" } else { stderr };
            return Err(status)
                .context(format!("--- rustdoc stderr\n{stderr}"))
                .context("`rustdoc` did not succeed")
                .or_else(with_notes!(emit_warning, tracker.notes()))?;
        } else {
            if level_enabled!(Level::TRACE) {
                let stderr = String::from_utf8_lossy(&result.output.stderr);
                let stderr = stderr.trim_end();
                let stderr = if stderr.is_empty() { "(empty)" } else { stderr };
                trace!("--- rustdoc stderr\n{stderr}");
            }
        }

        let output = BuildOutput {
            metadata: &metadata,
            packages,
            stdout: {
                let path = tempdir.path().join(temp_crate!()).join("index.html");
                std::fs::read_to_string(&path)
                    .with_path_debug(&path)
                    .context("failed to read from `rustdoc` output from file")
                    .or_else(with_bug_report!(emit_error))?
            },
            stderr,
            target,
        };

        tracker.rustdoc_output(output);
    }

    Ok(())
}

struct BuildCounter {
    num_builds: usize,
    num_failed: usize,
}

impl BuildCounter {
    fn new(num_builds: usize) -> Self {
        Self {
            num_builds,
            num_failed: 0,
        }
    }

    fn prebuild(&self, id: usize, build: &Builder) {
        if self.num_builds == 1 {
            info!("generating docs")
        } else {
            info!("running build #{id} {:?}", build.debug())
        }
    }

    fn postbuild(&mut self, id: usize, result: Result<(), ()>) {
        if result.is_err() {
            self.num_failed += 1;
        }
        if self.num_builds != 1 {
            if result.is_err() {
                warn!("build #{id} has failed")
            } else {
                info!("build #{id} done")
            }
        }
    }

    fn finish(self) -> Result<()> {
        if self.num_builds == self.num_failed {
            if self.num_builds == 1 {
                bail!("build failed")
            } else {
                bail!("all builds have failed")
            }
        }
        if self.num_failed != 0 {
            warn!("some builds have failed")
        }
        Ok(())
    }
}

pub struct BuildOutput<'a> {
    pub metadata: &'a cargo_metadata::Metadata,
    pub packages: HashMap<&'a str, &'a cargo_metadata::Package>,
    pub stdout: String,
    pub stderr: Vec<Diagnostic>,
    pub target: Option<TargetTriple>,
}

type TargetTriple = Arc<str>;

struct CargoRecorder {
    paths: PathMapper,
    targets: BTreeSet<TargetTriple>,
    crate_names: HashMap<PackageId, String>,
    libs: HashMap<PackageId, ArtifactMap>,
    docs: HashMap<PackageId, ArtifactMap>,
    term: CargoProgress,
}

#[derive(Default)]
struct ArtifactMap(HashMap<Option<TargetTriple>, Utf8PathBuf>);

struct Artifacts<'a> {
    package_id: &'a PackageId,
    crate_name: &'a str,
    lib: Utf8PathBuf,
    doc: Option<Utf8PathBuf>,
}

impl CargoRecorder {
    fn new(paths: PathMapper) -> Self {
        Self {
            paths,
            targets: Default::default(),
            crate_names: Default::default(),
            libs: Default::default(),
            docs: Default::default(),
            term: Default::default(),
        }
    }

    fn files(&'_ self, target: &Option<TargetTriple>) -> impl Iterator<Item = Artifacts<'_>> {
        self.libs.iter().filter_map(|(package_id, files)| {
            let crate_name = self.crate_names.get(package_id)?;

            let lib = files.get(target)?;
            let lib = self.paths.lib_path(lib);

            let doc = (self.docs.get(package_id)).and_then(|files| files.get(target));
            let doc = doc.map(|path| self.paths.doc_path(path));

            Some(Artifacts {
                package_id,
                crate_name,
                lib,
                doc,
            })
        })
    }

    fn targets(&self, specified: &[String]) -> Vec<Option<TargetTriple>> {
        if self.targets.is_empty() {
            vec![None]
        } else {
            let mut targets = self.targets.iter().cloned().map(Some).collect::<Vec<_>>();
            targets.sort_by(|t1, t2| {
                let t1 = t1.as_deref().expect("mapped to Some(..)");
                let t2 = t2.as_deref().expect("mapped to Some(..)");
                match (
                    specified.iter().position(|s| *s == t1),
                    specified.iter().position(|s| *s == t2),
                ) {
                    (Some(o1), Some(o2)) => o1.cmp(&o2),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                }
            });
            targets
        }
    }

    fn record(&mut self, mut proc: Subprocess, ticker: tracing::Span) -> Result<()> {
        let stderr = self.term.ticker(ticker, proc.stderr()?);

        let mut success = false;
        let mut rustc_errors = vec![];

        for msg in (proc.stdout())?
            .pipe(BufReader::new)
            .pipe(cargo_metadata::Message::parse_stream)
        {
            let Ok(msg) = msg
                .tap_ok(|msg| trace!("{msg:?}"))
                .context("error while reading from cargo")
                .or_else(emit_warning!())
            else {
                continue;
            };
            match msg {
                cargo_metadata::Message::CompilerArtifact(artifact) => {
                    self.update_unit(artifact);
                }
                cargo_metadata::Message::BuildFinished(finished) => {
                    success = finished.success;
                }
                cargo_metadata::Message::CompilerMessage(message) => {
                    let message = (message.message.rendered)
                        .unwrap_or_else(|| format!("{}\n", message.message.message));
                    rustc_errors.push(message);
                }
                _ => {}
            }
        }

        let result = proc.result()?;

        let error = if let Some(status) = result.status() {
            Some(status)
        } else if !success {
            (result.repr.as_context())
                .context("cargo finished with errors")
                .pipe(Some)
        } else {
            None
        };

        if let Some(error) = error {
            let cargo_stderr = stderr
                .join()
                .map_err(|_| anyhow!("failed to recover stderr"))
                .or_else(emit_debug!())
                .unwrap_or_default();

            let cargo_stderr = if let Some(stderr) = cargo_stderr {
                stderr.join("\n")
            } else {
                "(see logs above)".into()
            };

            let rustc_errors = rustc_errors.join("");

            let cargo_stderr = cargo_stderr
                .trim_end()
                .pipe(|s| if s.is_empty() { "(empty)" } else { s });
            let rustc_errors = rustc_errors
                .trim_end()
                .pipe(|s| if s.is_empty() { "(empty)" } else { s });

            let error = error
                .context(format!("--- cargo stderr\n{cargo_stderr}"))
                .context(format!("--- rustc errors\n{rustc_errors}"));

            Err(error)
        } else {
            Ok(())
        }
    }

    fn update_unit(&mut self, artifact: cargo_metadata::Artifact) {
        let cargo_metadata::Artifact {
            package_id,
            target: cargo_metadata::Target { name, kind, .. },
            filenames,
            ..
        } = artifact;

        match kind.first() {
            Some(cargo_metadata::TargetKind::ProcMacro) => {}
            Some(cargo_metadata::TargetKind::Lib) => {}
            Some(cargo_metadata::TargetKind::RLib) => {}
            Some(cargo_metadata::TargetKind::DyLib) => {}
            Some(cargo_metadata::TargetKind::StaticLib) => {}
            _ => return,
        }

        self.crate_names.insert(package_id.clone(), name);

        for path in filenames {
            self.update_file(package_id.clone(), &path)
                .context("error while collecting compiler artifacts")
                .or_else(emit_warning!())
                .ok();
        }
    }

    fn update_file(&mut self, id: PackageId, path: &Utf8Path) -> Result<()> {
        let path = self.paths.relative_path(path)?;

        match path.extension() {
            Some("html") if path.file_name() == Some("index.html") => {
                let target = (path.components())
                    .nth_back(3)
                    .map(|dir| self.put_target(dir.as_str()));

                (self.docs.entry(id).or_default().0).insert(target, path.to_owned());
            }

            Some(kind @ ("rmeta" | "rlib" | "so" | "dylib" | "dll")) => {
                let target = match path.parent().and_then(|dir| dir.file_name()) {
                    // build dir v2
                    // https://blog.rust-lang.org/2026/03/13/call-for-testing-build-dir-layout-v2/
                    Some("out") => path.components().nth_back(6),
                    // build dir v1
                    Some("deps") => path.components().nth_back(3),
                    _ => bail!("unsupported path pattern {path:?}"),
                }
                .map(|dir| self.put_target(dir.as_str()));

                if kind == "rmeta" {
                    (self.libs.entry(id).or_default().0)
                        .entry(target)
                        .or_insert_with(|| path.to_owned());
                } else {
                    (self.libs.entry(id).or_default().0).insert(target, path.to_owned());
                }
            }

            _ => {}
        }

        Ok(())
    }

    fn put_target(&mut self, target: &str) -> TargetTriple {
        if let Some(target) = self.targets.get(target) {
            target.clone()
        } else {
            let target = Arc::<str>::from(target);
            self.targets.insert(target.clone());
            target
        }
    }
}

impl ArtifactMap {
    fn get(&self, target: &Option<TargetTriple>) -> Option<&Utf8PathBuf> {
        if let Some(path) = self.0.get(target) {
            Some(path)
        } else if target.is_some() {
            self.0.get(&None)
        } else {
            None
        }
    }
}

struct PathMapper {
    host: WorkspacePaths,
    build: Option<WorkspacePaths>,
}

struct WorkspacePaths {
    target_dir: Utf8PathBuf,
    build_dir: Option<Utf8PathBuf>,
}

impl PathMapper {
    fn new(host: &cargo_metadata::Metadata, build: Option<&cargo_metadata::Metadata>) -> Self {
        Self {
            host: WorkspacePaths {
                target_dir: host.target_directory.clone(),
                build_dir: host.build_directory.clone(),
            },
            build: if let Some(cargo_metadata::Metadata {
                target_directory,
                build_directory,
                ..
            }) = build
            {
                Some(WorkspacePaths {
                    target_dir: target_directory.clone(),
                    build_dir: build_directory.clone(),
                })
            } else {
                None
            },
        }
    }

    fn relative_path<'a>(&self, path: &'a Utf8Path) -> Result<&'a Utf8Path> {
        let WorkspacePaths {
            target_dir,
            build_dir,
        } = self.build.as_ref().unwrap_or(&self.host);
        if let Some(root) = &build_dir
            && let Ok(path) = path.strip_prefix(root)
        {
            Ok(path)
        } else if let Ok(path) = path.strip_prefix(target_dir) {
            Ok(path)
        } else {
            bail!("{path:?} is not within workspace")
        }
    }

    fn doc_path(&self, path: &Utf8Path) -> Utf8PathBuf {
        self.host.target_dir.join(path)
    }

    fn lib_path(&self, path: &Utf8Path) -> Utf8PathBuf {
        let Self { host, build } = self;
        let root = if let Some(build) = build {
            build.build_dir.as_ref().unwrap_or(&build.target_dir)
        } else {
            host.build_dir.as_ref().unwrap_or(&host.target_dir)
        };
        root.join(path)
    }
}

#[instrument(skip_all)]
fn resolve_packages(
    metadata: &cargo_metadata::Metadata,
    options: &BuildOptions,
    manifest_dir: &Path,
    notes: &DiagnosticNotes,
) -> Result<PackageResolution, ()> {
    let BuildOptions {
        packages,
        features,
        cargo,
        ..
    } = options;

    let packages = match packages.as_deref() {
        None => &[PackageSpec::Selector(Default::default())],
        Some(packages) => packages,
    };

    let pkgs = packages.iter().flat_map(|spec| match spec {
        PackageSpec::Name(name) => vec![(name, false)],
        PackageSpec::Selector(PackageSelector {
            name: Some(name),
            dependencies,
            ..
        }) => {
            vec![(name, *dependencies)]
        }
        PackageSpec::Selector(PackageSelector {
            workspace,
            dependencies,
            ..
        }) => match workspace {
            WorkspaceMember::None => vec![],
            WorkspaceMember::Default => {
                if metadata.workspace_default_members.is_available() {
                    metadata.workspace_default_packages()
                } else {
                    metadata.workspace_packages()
                }
            }
            WorkspaceMember::All => metadata.workspace_packages(),
        }
        .iter()
        .map(|pkg| (&*pkg.name, *dependencies))
        .collect(),
    });

    let mut trees = HashMap::<_, BTreeSet<_>>::new();
    for (pkg, dep) in pkgs {
        let depth = if dep { "1" } else { "0" };
        trees.entry(depth).or_default().insert(pkg);
    }

    let command = || {
        cargo
            .command("tree")
            .options("--features", features.list())
            .flag("--all-features", features.all_features())
            .flag("--no-default-features", features.no_default_features())
            .flag("--no-dedupe", true)
            .options("--format", ["{p}"])
            .options("--prefix", ["none"])
            .options("--edges", ["normal"])
            .tap_mut(
                // https://github.com/babashka/process/discussions/179#discussioncomment-14367528
                #[cfg(windows)]
                |cmd| cmd.env("MSYS", "noglob").pipe(drop),
                #[cfg(not(windows))]
                |_| (),
            )
    };

    let resolved = trees
        .iter()
        .map(|(depth, packages)| {
            let stdout = command()
                .options("--package", packages)
                .options("--depth", [depth])
                .runner(&cargo.runner)
                .current_dir(manifest_dir)
                .run()
                .result()?
                .output()?
                .stdout;
            Ok(String::from_utf8(stdout)?)
        })
        .collect::<Result<Vec<_>>>()
        .context("error while resolving package versions")
        .or_else(|error| {
            let error = if let Some(output) = error.downcast_ref::<SubprocessResult>()
                && (output.stderr())
                    .contains("cannot specify features for packages outside of workspace")
            {
                anyhow! { "{error:?}\n{}", doc_link! {
                    help = "faq#cannot-specify-features-for-packages-outside-of-workspace"
                } }
            } else {
                anyhow!("{error:?}")
            };
            with_notes!(emit_warning, notes)(error)
        })?
        .iter()
        .flat_map(|output| {
            output.lines().filter_map(|line| {
                let mut iter = line.split(' ');
                let name = iter.next()?.to_owned();
                let version = iter.next()?;
                let version = version.strip_prefix('v')?.to_owned();
                Some((name, version))
            })
        })
        .collect::<BTreeSet<_>>();

    for (name, _) in resolved.iter() {
        for set in trees.values_mut() {
            set.remove(name);
        }
    }

    let unresolved = trees.into_values().flatten().collect::<BTreeSet<_>>();

    if !unresolved.is_empty() {
        warn! { "could not determine the versions of these packages: {unresolved:#?}\n\
        note: dev and build dependencies are excluded\n\
        {}", doc_link!(help = "faq#could-not-determine-the-versions-of-these-packages") };
    }

    Ok(PackageResolution(resolved))
}

fn load_docs_rs_options(
    builder: &mut Builder,
    metadata: &cargo_metadata::Metadata,
    packages: &PackageResolution,
) -> Result<()> {
    let selected = if packages.is_empty() {
        metadata.workspace_default_packages()
    } else {
        (metadata.workspace_members)
            .iter()
            .filter_map(|id| {
                let pkg = &metadata[id];
                if packages.contains(pkg) {
                    Some(pkg)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };

    if selected.is_empty() {
        bail!("build config did not select any workspace package to read config from")
    }
    if selected.len() > 1 {
        bail!("build config selected multiple workspace packages to read config from")
    }

    let package_name = || format!("the selected workspace package is {:?}", *selected[0].name);

    let metadata = &selected[0].metadata;
    let metadata = (|| metadata.get("docs")?.get("rs")?.as_object())()
        .with_context(package_name)
        .context("package has no [package.metadata.docs.rs] table")?
        .clone();

    let mut metadata = metadata;
    let default_target = metadata.remove("default-target");
    let targets = metadata.remove("targets");
    let additional_targets = metadata.remove("additional-targets");

    let options = serde_json::from_value::<BuildOptions>(metadata.into())
        .with_context(package_name)
        .context("failed to deserialize config from the [package.metadata.docs.rs] table")?;

    builder.options.prepend(&options);

    if builder.targets.is_empty() {
        if let Some(target) = default_target {
            let target = serde_json::from_value::<String>(target)
                .with_context(package_name)
                .context("could not read `default-target` as a string")?;
            builder.targets.push(target);
        }
        if let Some(targets) = targets {
            let targets = serde_json::from_value::<Vec<String>>(targets)
                .with_context(package_name)
                .context("could not read `targets` as a list of strings")?;
            builder.targets.extend(targets);
        }
        if let Some(targets) = additional_targets {
            let targets = serde_json::from_value::<Vec<String>>(targets)
                .with_context(package_name)
                .context("could not read `additional-targets` as a list of strings")?;
            builder.targets.extend(targets);
        }
    } else {
        info! { "ignoring target-related options in [package.metadata.docs.rs] because \
        `build.targets` has been defined in book.toml" }
    }

    Ok(())
}

fn resolve_prelude(
    tracker: &mut LinkTracker<'_>,
    metadata: &cargo_metadata::Metadata,
    packages: &PackageResolution,
) -> Option<String> {
    let default_packages = metadata.workspace_default_packages();
    if default_packages.len() != 1 {
        let reason = "workspace has multiple default members";
        tracker.notes().mark_preludes_not_derived_because(reason);
        return None;
    }

    let pkg = default_packages[0];
    if !packages.contains(pkg) {
        let reason =
            "the default workspace member has been filtered out by the `build.packages` option";
        tracker.notes().mark_preludes_not_derived_because(reason);
        return None;
    }

    let Some(lib) = pkg.targets.iter().find_map(|t| {
        if t.is_lib() || t.is_dylib() || t.is_proc_macro() || t.is_rlib() {
            Some(format!("{}::*", t.name))
        } else {
            None
        }
    }) else {
        let reason = "the default workspace member is not a library";
        tracker.notes().mark_preludes_not_derived_because(reason);
        return None;
    };

    Some(lib)
}

#[derive(Default)]
struct PackageResolution(BTreeSet<(String, String)>);

impl PackageResolution {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn contains(&self, pkg: &cargo_metadata::Package) -> bool {
        if self.is_empty() {
            true
        } else {
            let spec = (pkg.name.to_string(), pkg.version.to_string());
            self.0.contains(&spec)
        }
    }

    fn to_args(&self) -> Vec<String> {
        (self.0.iter())
            .map(|(name, version)| format!("{name}@{version}"))
            .collect()
    }
}

fn into_cargo_config(key: &str, value: impl Into<toml::Value>) -> String {
    format!("{key}={}", value.into())
}

struct CargoProgress {
    cargo_options: &'static [&'static str],
    term_progress: bool,
}

impl CargoProgress {
    #[must_use]
    fn ticker(
        &self,
        ticker: tracing::Span,
        stderr: process::ChildStderr,
    ) -> JoinHandle<Option<Vec<String>>> {
        let term_progress = self.term_progress;
        let line_ending = if term_progress { b'\r' } else { b'\n' };
        let visible = level_enabled!(dyn ticker.metadata());

        std::thread::spawn(move || {
            let mut buffer = vec![];
            let mut reader = BufReader::new(stderr);

            loop {
                let mut buf = vec![];
                let Ok(1..) = reader.read_until(line_ending, &mut buf) else {
                    break;
                };
                let buf = String::from_utf8_lossy(&buf);

                for line in buf.lines() {
                    let ending = line.as_bytes().last();
                    match (visible, term_progress, ending) {
                        (true, true, Some(b'\r')) | (true, false, _) => {
                            ticker_event!(&ticker, Level::INFO, "{}", line.trim_end());
                        }
                        _ => {
                            buffer.push(line.trim_end().to_owned());
                        }
                    }
                }
            }

            if visible && !term_progress {
                None
            } else {
                Some(buffer)
            }
        })
    }
}

impl Default for CargoProgress {
    fn default() -> Self {
        if is_logging() {
            Self {
                cargo_options: &["term.color = 'never'", "term.progress.when = 'never'"],
                term_progress: false,
            }
        } else {
            Self {
                cargo_options: &[
                    "term.quiet = true",
                    "term.progress.when = 'always'",
                    "term.progress.width = 1024",
                ],
                term_progress: true,
            }
        }
    }
}

fn print_rustc_json(items: &[Diagnostic]) -> String {
    items.iter().fold(String::new(), |mut error, diag| {
        if let Some(rendered) = &diag.rendered {
            write!(&mut error, "{}", rendered)
        } else {
            writeln!(&mut error, "{}", diag.message.trim())
        }
        .expect_fmt();
        error
    })
}

trait CargoMetadataUtil {
    fn into_cargo_metadata(self) -> Result<cargo_metadata::Metadata>;
}

impl CargoMetadataUtil for Subprocess {
    fn into_cargo_metadata(self) -> Result<cargo_metadata::Metadata> {
        let stdout = String::from_utf8(self.result()?.output()?.stdout)?;
        Ok(cargo_metadata::MetadataCommand::parse(stdout)?)
    }
}

pub fn symlink_dir_all(source: impl AsRef<Path>, target: impl AsRef<Path>) -> Result<()> {
    // ensure no trailing slash
    let target = if let Some(name) = target.as_ref().file_name() {
        target.as_ref().with_file_name(name)
    } else {
        target.as_ref().to_owned()
    };

    let mkdir = if let Some(parent) = target.parent() {
        // this could fail due to a parent being a symlink
        // don't bail early unless `symlink_dir` actually fails
        std::fs::create_dir_all(parent)
    } else {
        Ok(())
    };

    #[cfg(not(windows))]
    fn symlink_dir(existing: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(existing, link)
    }
    /// On Windows, symlink creation is a privileged action[^1], which requires the user
    /// to either enable Developer Mode[^2] or run the program with elevated privileges.
    ///
    /// We first try to create a symlink, and then fall back to creating an [NTFS junction]
    /// if symlinking is not possible.
    ///
    /// [NTFS junction]: https://learn.microsoft.com/en-us/windows/win32/FileIO/hard-links-and-junctions#junctions
    /// [^1]: https://doc.rust-lang.org/std/os/windows/fs/fn.symlink_dir.html#limitations
    /// [^2]: https://blogs.windows.com/windowsdeveloper/2016/12/02/symlinks-windows-10/
    #[cfg(windows)]
    fn symlink_dir(existing: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(existing, link)
            .or_else(|_| junction::create(existing, link))
    }

    #[cfg(not(windows))]
    fn remove_symlink(path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)
    }
    /// On Windows, [RemoveDirectory] can be used to either remove a directory symlink
    /// or an NTFS junction.
    ///
    /// [RemoveDirectory]: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-removedirectoryw#remarks
    #[cfg(windows)]
    fn remove_symlink(path: &Path) -> std::io::Result<()> {
        std::fs::remove_dir(path)
    }

    match symlink_dir(source.as_ref(), target.as_ref()) {
        Ok(()) => Ok(()),

        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_symlink(&target)
                .with_path_debug(&target)
                .context("failed to remove existing symlink at:")?;
            symlink_dir_all(source, target)
        }

        Err(e) => if let Err(mkdir) = mkdir {
            Err(e).context(mkdir)
        } else {
            Err(anyhow!(e))
        }
        .with_debug(target.as_path(), "target")
        .with_debug(source.as_ref(), "source")
        .context("failed to create a symlink between these paths:")?,
    }
}

impl CargoRecorder {
    fn debug(&self, metadata: &cargo_metadata::Metadata) -> impl Debug {
        std::fmt::from_fn(|f| {
            let mut f = f.debug_struct("CompilerOutput");

            let Self {
                paths,
                crate_names,
                targets,
                libs,
                docs,
                term: _,
            } = self;

            let crates = std::fmt::from_fn(|f| {
                let mut items = crate_names
                    .iter()
                    .map(|(id, name)| (name, &id.repr))
                    .collect::<Vec<_>>();
                items.sort();
                f.debug_map().entries(items).finish()
            });

            return f
                .field("targets", &targets)
                .field("crates", &crates)
                .field("libs", &sorted_artifacts(libs, metadata))
                .field("docs", &sorted_artifacts(docs, metadata))
                .field("paths", paths)
                .finish_non_exhaustive();

            fn sorted_artifacts(
                map: &HashMap<PackageId, ArtifactMap>,
                metadata: &cargo_metadata::Metadata,
            ) -> impl Debug {
                std::fmt::from_fn(|f| {
                    let mut f = f.debug_map();
                    let mut items = map
                        .iter()
                        .flat_map(|(id, files)| {
                            let cargo_metadata::Package { name, version, .. } = &metadata[id];
                            (files.0.iter())
                                .map(move |(target, file)| (name, version, target, file))
                        })
                        .collect::<Vec<_>>();
                    items.sort();
                    for (name, version, target, file) in items {
                        let target = std::fmt::from_fn(|f| {
                            if let Some(target) = target {
                                write!(f, " [{target}]")
                            } else {
                                Ok(())
                            }
                        });
                        f.entry(&format_args!("\"{name} {version}{target}\""), &file);
                    }
                    f.finish()
                })
            }
        })
    }
}

impl Debug for PathMapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut f = f.debug_struct("PathMapper");
        if let Some(build) = &self.build {
            f.field(
                "target",
                &format_args!(
                    "{host:?}:{build:?}",
                    host = self.host.target_dir,
                    build = build.target_dir,
                ),
            );
            if build.build_dir.as_ref() != Some(&build.target_dir) {
                f.field(
                    "build",
                    &format_args!(
                        "{host:?}:{build:?}",
                        host = self.host.build_dir,
                        build = build.build_dir,
                    ),
                );
            }
        } else {
            f.field("target", &self.host.target_dir);
            if self.host.build_dir.as_ref() != Some(&self.host.target_dir) {
                f.field("build", &self.host.build_dir);
            }
        }
        f.finish()
    }
}

impl Debug for PackageResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut f = f.debug_set();
        for (k, v) in self.0.iter() {
            f.entry(&format_args!("{k}@{v}"));
        }
        f.finish()
    }
}
