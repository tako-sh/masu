use std::collections::{BTreeMap, HashSet};

use crate::builder::{BuildOptions, NamedBaseImage};
use crate::dockerfile::{self, Instruction};
use crate::platform::Platform;
use crate::reference::ImageRef;
use crate::store::CacheKind;
use crate::{BuildError, Result};

#[derive(Clone, Debug)]
pub enum BaseSpec {
    Scratch,
    Stage(usize),
    Registry(ImageRef),
    NamedContext(String),
}

#[derive(Clone, Debug)]
pub struct StagePlan {
    pub index: usize,
    pub name: Option<String>,
    pub base: BaseSpec,
    pub instructions: Vec<Instruction>,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub global_args: BTreeMap<String, String>,
    pub stages: Vec<StagePlan>,
    pub target: usize,
    pub platform: Platform,
    pub required: Vec<bool>,
    pub registry_bases: Vec<ImageRef>,
}

impl Plan {
    pub fn parse(instructions: Vec<Instruction>, opts: &BuildOptions) -> Result<Self> {
        let mut global = builtin_args(opts.platform.clone());
        let mut stages: Vec<StagePlan> = Vec::new();
        for instruction in instructions {
            match instruction.keyword.as_str() {
                "from" => {
                    let (base, name) = parse_from(
                        &instruction.args,
                        &global,
                        opts.platform.clone(),
                        &stages,
                        &opts.named_contexts,
                        &opts.named_context_bases,
                    )?;
                    if let Some(name) = &name
                        && stages.iter().any(|s| {
                            s.name
                                .as_deref()
                                .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        })
                    {
                        return Err(BuildError::new(format!(
                            "Dockerfile line {}: duplicate stage name '{}'",
                            instruction.line, name
                        )));
                    }
                    stages.push(StagePlan {
                        index: stages.len(),
                        name,
                        base,
                        instructions: Vec::new(),
                    });
                }
                "arg" if stages.is_empty() => {
                    if let Some((name, Some(value))) =
                        parse_arg(&instruction.args, &global, opts, Some(&global))?
                    {
                        global.insert(name, value);
                    }
                }
                _ => {
                    let stage = stages.last_mut().ok_or_else(|| {
                        BuildError::new(format!(
                            "Dockerfile line {}: {} is not allowed before the first FROM",
                            instruction.line,
                            instruction.keyword.to_ascii_uppercase()
                        ))
                    })?;
                    stage.instructions.push(instruction);
                }
            }
        }
        if stages.is_empty() {
            return Err(BuildError::new("Dockerfile has no FROM instruction"));
        }
        let target = match &opts.target {
            None => stages.len() - 1,
            Some(raw) => find_stage(&stages, raw)
                .ok_or_else(|| BuildError::new(format!("unknown build target '{raw}'")))?,
        };

        // A stage may only depend on earlier stages. A reverse walk therefore
        // visits each reachable stage once, including transitive dependencies.
        let mut required = vec![false; stages.len()];
        required[target] = true;
        let mut external = Vec::new();
        for stage in stages[..=target].iter().rev() {
            if !required[stage.index] {
                continue;
            }
            if let BaseSpec::Stage(parent) = stage.base {
                required[parent] = true;
            }
            for instruction in &stage.instructions {
                for source in instruction_sources(instruction)
                    .map_err(|e| e.context(format!("Dockerfile line {}", instruction.line)))?
                {
                    if let Some(index) = find_stage(&stages, &source) {
                        if index >= stage.index {
                            return Err(BuildError::new(format!(
                                "Dockerfile line {}: source '{source}' must refer to an earlier build stage",
                                instruction.line
                            )));
                        }
                        required[index] = true;
                    } else if !opts.named_contexts.contains_key(&source) {
                        if instruction.keyword == "run" || source.parse::<usize>().is_ok() {
                            return Err(BuildError::new(format!(
                                "Dockerfile line {}: '{source}' is not an earlier stage or named context",
                                instruction.line
                            )));
                        }
                        let reference = ImageRef::parse(&source).map_err(|e| {
                            e.context(format!("Dockerfile line {}: COPY --from", instruction.line))
                        })?;
                        external.push(reference);
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        let registry_bases = stages
            .iter()
            .filter_map(|stage| match &stage.base {
                BaseSpec::Registry(reference) if required[stage.index] => Some(reference.clone()),
                _ => None,
            })
            .chain(external)
            .filter(|r| seen.insert(r.canonical_name()))
            .collect();
        Ok(Self {
            global_args: global,
            stages,
            target,
            platform: opts.platform.clone(),
            required,
            registry_bases,
        })
    }

    // A single local COPY into an empty image writes ownership directly
    // into tar headers. No tree to unpack, no inherited ONBUILD, no RUN.
    // Keep other plans on the mapped path, including external COPY sources.
    pub fn direct_scratch(&self) -> bool {
        let stage = &self.stages[self.target];
        if !matches!(stage.base, BaseSpec::Scratch)
            || !self.registry_bases.is_empty()
            || self.required[..self.target].contains(&true)
        {
            return false;
        }
        let mut copied = false;
        for instruction in &stage.instructions {
            match instruction.keyword.as_str() {
                "copy" if !copied => copied = true,
                "arg" | "cmd" | "entrypoint" | "env" | "expose" | "healthcheck" | "label"
                | "maintainer" | "onbuild" | "shell" | "stopsignal" | "user" | "volume" => {}
                _ => return false,
            }
        }
        true
    }

    // COPY --from and RUN bind mounts read the live tree. Only FROM
    // inherits the layer chain, including through an intermediate parent.
    pub fn needs_layers(&self, index: usize) -> bool {
        index == self.target
            || self.stages[..=self.target].iter().any(|stage| {
                self.required[stage.index]
                    && matches!(stage.base, BaseSpec::Stage(parent) if parent == index)
            })
    }

    // The final RUN is observable only through one contiguous group of
    // copies. Require a known destination before looking up the group.
    // Any subsequent local inputs are always read separately.
    pub fn output_copies(&self, index: usize, run: &Instruction) -> Option<Vec<&str>> {
        let target = &self.stages[self.target];
        if index + 1 != self.target
            || run.keyword != "run"
            || self.stages[index].instructions.last() != Some(run)
        {
            return None;
        }
        let start = self.independent_prefix();
        if start == 0 && !matches!(target.base, BaseSpec::Scratch) {
            return None;
        }
        let mut copies = Vec::new();
        for (i, instruction) in target.instructions[start..].iter().enumerate() {
            match instruction.keyword.as_str() {
                "copy" if instruction.heredocs.is_empty() => {
                    match dockerfile::copy_prefix(&instruction.args, true).ok()?.from {
                        Some(source)
                            if copies.len() == i && self.find_stage(&source) == Some(index) =>
                        {
                            copies.push(instruction.args.as_str());
                        }
                        None if start != 0 => (),
                        _ => return None,
                    }
                }
                "arg" | "cmd" | "entrypoint" | "env" | "expose" | "healthcheck" | "label"
                | "maintainer" | "onbuild" | "shell" | "stopsignal" | "user" | "volume" => (),
                _ => return None,
            }
        }
        (!copies.is_empty()).then_some(copies)
    }

    // A separate registry base may begin with its own setup commands.
    // Stop before any COPY, ADD, RUN flags (including mounts), or other
    // potential dependency. Leave inherited triggers to the serial path.
    pub fn independent_prefix(&self) -> usize {
        let target = &self.stages[self.target];
        if !matches!(target.base, BaseSpec::Registry(_))
            || !self.required[..self.target].contains(&true)
        {
            return 0;
        }
        let mut end = 0;
        for (index, instruction) in target.instructions.iter().enumerate() {
            match instruction.keyword.as_str() {
                "run" if !instruction.args.trim_start().starts_with("--") => end = index + 1,
                "arg" | "env" | "workdir" | "shell" | "user" | "label" => {
                    if end != 0 {
                        end = index + 1;
                    }
                }
                _ => break,
            }
        }
        end
    }

    pub fn base_kind(&self, reference: &ImageRef) -> CacheKind {
        // A single reference can supply both stages. Keep the higher priority.
        let mut kind = CacheKind::Builder;
        for stage in self.stages.iter().take(self.target + 1) {
            if self.required[stage.index]
                && let BaseSpec::Registry(base) = &stage.base
                && base.canonical_name() == reference.canonical_name()
            {
                if stage.index != self.target {
                    return CacheKind::Builder;
                }
                kind = CacheKind::Runtime;
            }
        }
        kind
    }

    pub fn find_stage(&self, raw: &str) -> Option<usize> {
        find_stage(&self.stages, raw)
    }
}

fn find_stage(stages: &[StagePlan], raw: &str) -> Option<usize> {
    if let Ok(index) = raw.parse::<usize>() {
        return (index < stages.len()).then_some(index);
    }
    stages.iter().position(|s| {
        s.name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(raw))
    })
}

fn instruction_sources(instruction: &Instruction) -> Result<Vec<String>> {
    let mut sources = Vec::new();
    match instruction.keyword.as_str() {
        "copy" | "add" => {
            let prefix = dockerfile::copy_prefix(&instruction.args, instruction.keyword == "copy")?;
            sources.extend(prefix.from);
        }
        "run" => {
            let mut rest = instruction.args.trim_start();
            while let Some((flag, value)) = dockerfile::next_run_flag(&mut rest)? {
                if flag == "--mount"
                    && let Some(from) = dockerfile::mount_options(value)?.from
                    && from != "context"
                {
                    sources.push(from);
                }
            }
        }
        _ => {}
    }
    Ok(sources)
}

fn builtin_args(platform: Platform) -> BTreeMap<String, String> {
    let host = Platform::host();
    BTreeMap::from([
        ("TARGETPLATFORM".into(), platform.to_string()),
        ("TARGETOS".into(), platform.os.clone()),
        ("TARGETARCH".into(), platform.arch.clone()),
        (
            "TARGETVARIANT".into(),
            platform.variant.clone().unwrap_or_else(|| {
                if platform.arch == "arm64" {
                    "v8".into()
                } else {
                    String::new()
                }
            }),
        ),
        ("BUILDPLATFORM".into(), host.to_string()),
        ("BUILDOS".into(), host.os.clone()),
        ("BUILDARCH".into(), host.arch.clone()),
        (
            "BUILDVARIANT".into(),
            if host.arch == "arm64" {
                "v8".into()
            } else {
                String::new()
            },
        ),
    ])
}

fn parse_from(
    args: &str,
    global: &BTreeMap<String, String>,
    platform: Platform,
    stages: &[StagePlan],
    named_contexts: &BTreeMap<String, std::path::PathBuf>,
    named_bases: &BTreeMap<String, NamedBaseImage>,
) -> Result<(BaseSpec, Option<String>)> {
    let words = dockerfile::expand_words(args, global)?;
    if words.is_empty() {
        return Err(BuildError::new("FROM requires an image reference"));
    }
    let mut index = 0usize;
    if words[index].starts_with("--") {
        let flag = &words[index];
        if let Some(value) = flag.strip_prefix("--platform=") {
            let requested = Platform::parse(value).map_err(|e| {
                BuildError::unsupported(format!("unsupported FROM platform '{value}': {e}"))
            })?;
            if requested.os != platform.os || requested.arch != platform.arch {
                return Err(BuildError::unsupported(format!(
                    "unsupported FROM --platform={value}: does not match the requested target platform {platform}"
                )));
            }
        } else {
            return Err(BuildError::new(format!("unknown FROM flag '{flag}'")));
        }
        index += 1;
    }
    if index >= words.len() {
        return Err(BuildError::new("FROM requires an image reference"));
    }
    let source = words[index].clone();
    index += 1;
    let name = if index == words.len() {
        None
    } else if index + 2 == words.len() && words[index].eq_ignore_ascii_case("as") {
        let name = words[index + 1].clone();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err(BuildError::new(format!("invalid stage name '{name}'")));
        }
        Some(name)
    } else {
        return Err(BuildError::new("invalid FROM syntax"));
    };
    let base = if source.eq_ignore_ascii_case("scratch") {
        BaseSpec::Scratch
    } else if let Ok(stage_index) = source.parse::<usize>() {
        if stage_index < stages.len() {
            BaseSpec::Stage(stage_index)
        } else {
            BaseSpec::Registry(ImageRef::parse(&source)?)
        }
    } else if let Some(stage) = stages.iter().find(|stage| {
        stage
            .name
            .as_deref()
            .is_some_and(|stage_name| stage_name.eq_ignore_ascii_case(&source))
    }) {
        BaseSpec::Stage(stage.index)
    } else if named_contexts.contains_key(&source) {
        if named_bases.contains_key(&source) {
            BaseSpec::NamedContext(source.clone())
        } else {
            return Err(BuildError::unsupported(format!(
                "unsupported FROM named build context '{source}': image configuration is unavailable"
            )));
        }
    } else {
        BaseSpec::Registry(ImageRef::parse(&source)?)
    };
    Ok((base, name))
}

pub fn parse_arg(
    args: &str,
    vars: &BTreeMap<String, String>,
    opts: &BuildOptions,
    fallback: Option<&BTreeMap<String, String>>,
) -> Result<Option<(String, Option<String>)>> {
    let args = args.trim();
    if args.is_empty() {
        return Err(BuildError::new("ARG requires a name"));
    }
    let (name, default) = match args.split_once('=') {
        Some((name, value)) => (name.trim().to_string(), Some(value.trim())),
        None => (args.to_string(), None),
    };
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        return Err(BuildError::new(format!("invalid ARG name '{name}'")));
    }
    if let Some(value) = opts.build_args.get(&name) {
        return Ok(Some((name, Some(value.clone()))));
    }
    if let Some(default) = default {
        let value = dockerfile::expand_value(default, vars)?;
        return Ok(Some((name, Some(value))));
    }
    if let Some(fallback) = fallback
        && let Some(value) = fallback.get(&name)
    {
        return Ok(Some((name, Some(value.clone()))));
    }
    Ok(Some((name, None)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(dockerfile: &str) -> BuildOptions {
        let mut opts = BuildOptions::new(std::env::temp_dir());
        opts.platform = Platform::parse("linux/arm64").unwrap();
        opts.dockerfile = None;
        let _ = dockerfile;
        opts
    }

    #[test]
    fn file_consumers_do_not_inherit_layers_but_from_and_target_do() {
        let text = "FROM scratch AS src\nFROM src AS build\nFROM scratch AS unused\nFROM scratch\nCOPY --from=build /a /a";
        let plan = Plan::parse(dockerfile::parse(text).unwrap(), &options(text)).unwrap();
        assert!(plan.needs_layers(0));
        assert!(!plan.needs_layers(1));
        assert!(plan.needs_layers(3));
        let mut opts = options(text);
        opts.target = Some("build".into());
        let plan = Plan::parse(dockerfile::parse(text).unwrap(), &opts).unwrap();
        assert!(plan.needs_layers(1));
    }

    #[test]
    fn only_plain_setup_runs_before_the_first_dependency_are_independent() {
        for (target, end) in [
            ("alpine\nENV A=b\nRUN true\nWORKDIR /app", 3),
            ("alpine\nRUN true\nRUN false", 2),
            ("alpine\nRUN --mount=type=cache,target=/tmp true", 0),
            (
                "alpine\nRUN --mount=type=bind,from=build,target=/src true",
                0,
            ),
            ("alpine\nCOPY file /file\nRUN true", 0),
            ("build\nRUN true", 0),
            ("scratch\nRUN true", 0),
        ] {
            let text =
                format!("FROM alpine AS build\nFROM {target}\nCOPY --from=build /a /b\nRUN true");
            let plan = Plan::parse(dockerfile::parse(&text).unwrap(), &options(&text)).unwrap();
            assert_eq!(plan.independent_prefix(), end, "{target}");
        }
    }

    #[test]
    fn output_groups_require_complete_copy_consumers() {
        let plan_for = |target: &str| {
            let text = format!("FROM alpine AS build\nRUN first\nRUN last\nFROM {target}");
            Plan::parse(dockerfile::parse(&text).unwrap(), &options(&text)).unwrap()
        };
        let plan =
            plan_for("scratch\nCOPY --from=build /one /one\nCOPY --from=0 /two /two\nCMD /one");
        let source = &plan.stages[0].instructions;
        assert!(plan.output_copies(0, &source[0]).is_none());
        assert_eq!(
            plan.output_copies(0, &source[1]).unwrap(),
            ["--from=build /one /one", "--from=0 /two /two"]
        );
        let planned = plan_for(
            "alpine\nRUN true\nWORKDIR /app\nCOPY --from=build /one one\nCOPY --from=0 /two two\nCOPY local .",
        );
        assert_eq!(
            planned
                .output_copies(0, &planned.stages[0].instructions[1])
                .unwrap(),
            ["--from=build /one one", "--from=0 /two two"]
        );
        for target in [
            "alpine\nRUN true\nCOPY --from=build /a /b\nCOPY file /file\nCOPY --from=build /c /d",
            "alpine\nRUN true\nCOPY --from=build /a /b\nRUN true",
            "alpine\nRUN true\nCOPY --from=build /a /b\nCOPY --from=other /c /d",
            "build\nCOPY --from=build /a /b",
            "alpine\nCOPY --from=build /a /b",
            "scratch\nCOPY --from=build /a /b\nCOPY file /file",
            "scratch\nCOPY --from=build /a /b\nRUN true",
            "scratch\nARG DEST\nCOPY --from=build /a $DEST",
            "scratch\nCOPY --from=build /a /b\nCOPY --from=alpine /c /c",
        ] {
            let plan = plan_for(target);
            assert!(
                plan.output_copies(0, &plan.stages[0].instructions[1])
                    .is_none(),
                "{target}"
            );
        }
    }

    #[test]
    fn only_independent_scratch_layers_skip_mapped_builds() {
        let direct = |text| {
            Plan::parse(dockerfile::parse(text).unwrap(), &options(text))
                .unwrap()
                .direct_scratch()
        };
        assert!(direct("FROM scratch\nCOPY --chown=123:456 a /b\nUSER 123"));
        assert!(direct(
            "FROM alpine AS unused\nFROM scratch\nCOPY --link src/ /app/"
        ));
        for text in [
            "FROM alpine",
            "FROM scratch\nRUN true",
            "FROM scratch\nADD archive.tar /",
            "FROM scratch\nWORKDIR /work",
            "FROM scratch\nCOPY a /b\nCOPY c /d",
            "FROM scratch\nCOPY --from=alpine /a /b",
            "FROM scratch AS base\nFROM scratch\nCOPY --from=base /a /b",
        ] {
            assert!(!direct(text), "{text}");
        }
    }

    #[test]
    fn resolves_global_args_stage_names_and_targets() {
        let text = r#"
ARG BASE=alpine:3.22
FROM $BASE AS build
ARG VERSION=1.0
FROM build AS second
FROM debian:bookworm AS runtime
COPY --from=build /out /out
"#;
        let mut opts = options(text);
        opts.build_args.insert("BASE".into(), "busybox:1.37".into());
        let plan = Plan::parse(dockerfile::parse(text).unwrap(), &opts).unwrap();
        assert_eq!(plan.stages.len(), 3);
        assert_eq!(plan.target, 2);
        let bases = &plan.registry_bases;
        assert_eq!(bases.len(), 2);
        assert_eq!(bases[0].canonical_name(), "docker.io/library/busybox:1.37");
        assert_eq!(plan.find_stage("BUILD").unwrap(), 0);
        assert_eq!(plan.find_stage("2").unwrap(), 2);
        assert!(matches!(plan.stages[1].base, BaseSpec::Stage(0)));
        assert!(matches!(plan.stages[2].base, BaseSpec::Registry(_)));
    }

    #[test]
    fn resolves_named_image_contexts_and_classifies_stage_platform_limits() {
        let mut opts = options("");
        opts.named_contexts
            .insert("base".into(), std::env::temp_dir());
        opts.named_context_bases.insert(
            "base".into(),
            NamedBaseImage {
                config: serde_json::json!({
                    "config": {"Env": ["APP=base"]},
                    "history": [],
                }),
                layers: Vec::new(),
            },
        );
        let plan = Plan::parse(
            dockerfile::parse("FROM base AS runtime\nCOPY --from=base /a /b\n").unwrap(),
            &opts,
        )
        .unwrap();
        assert!(matches!(plan.stages[0].base, BaseSpec::NamedContext(ref name) if name == "base"));
        assert!(plan.registry_bases.is_empty());

        let err = Plan::parse(
            dockerfile::parse("FROM --platform=linux/amd64 alpine AS build\n").unwrap(),
            &options(""),
        )
        .unwrap_err();
        assert!(err.is_unsupported(), "{err}");
    }

    #[test]
    fn source_flags_fail_before_pulls_and_keep_the_instruction_line() {
        for (instruction, reason) in [
            ("COPY --from=$STAGE / /out/", "literal"),
            ("COPY --from=\"${STAGE}\" / /out/", "literal"),
            ("COPY --from=first --link --from=0 / /out/", "duplicate"),
            ("COPY --from= / /out/", "requires a source"),
            ("COPY --from=next / /out/", "earlier"),
            ("COPY --from=9 / /out/", "earlier"),
            ("ADD --from=first / /out/", "does not support"),
            ("RUN --mount=from=$STAGE,target=/app true", "literal"),
            (
                "RUN --mount from=first,from=0,target=/app true",
                "duplicate",
            ),
            ("RUN --mount=from=next,target=/app true", "earlier"),
        ] {
            let text = format!(
                "FROM scratch AS first\nFROM example.com/base AS next\nARG STAGE=first\n{instruction}\n"
            );
            let err = Plan::parse(dockerfile::parse(&text).unwrap(), &options("")).unwrap_err();
            assert!(
                err.to_string().starts_with("Dockerfile line 4:"),
                "{instruction}: {err}"
            );
            assert!(err.to_string().contains(reason), "{instruction}: {err}");
        }
    }

    #[test]
    fn discovers_only_reachable_sources_across_copy_mounts_and_parent_stages() {
        let text = r#"
FROM alpine AS first
FROM ignored AS unused
COPY --from=also-ignored /file /file
FROM first AS tools
FROM scratch AS data
COPY --from="TOOLS" /data /data
FROM scratch AS final
RUN --network none --mount type=bind,from='data',target=/mnt --mount=from=context,target=/src true
COPY --from=external:1 /file /first
COPY --from=external:1 /file /second
FROM ignored-later
"#;
        let mut opts = options("");
        opts.target = Some("FINAL".into());
        let plan = Plan::parse(dockerfile::parse(text).unwrap(), &opts).unwrap();
        assert_eq!(plan.required, [true, false, true, true, true, false]);
        assert_eq!(
            plan.registry_bases
                .iter()
                .map(ImageRef::canonical_name)
                .collect::<Vec<_>>(),
            [
                "docker.io/library/alpine:latest",
                "docker.io/library/external:1"
            ]
        );
    }

    #[test]
    fn rejects_unknown_targets_and_pre_from_instructions() {
        let opts = options("");
        let err = Plan::parse(
            dockerfile::parse("RUN echo hi\nFROM alpine\n").unwrap(),
            &opts,
        )
        .unwrap_err();
        assert!(!err.is_unsupported(), "{err}");
        let mut opts = options("");
        opts.target = Some("missing".into());
        assert!(Plan::parse(dockerfile::parse("FROM alpine\n").unwrap(), &opts).is_err());
    }
}
