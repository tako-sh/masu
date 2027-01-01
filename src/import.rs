//! Local, explicitly selected Docker context used only during migration.
//! Pass the staged archive to the usual load/restore path on either platform.
mod image;
use crate::{Command, Result, cli::VolumeCommand};
use clap::{Args, Subcommand};
use std::process::{Command as Process, Stdio};
use tempfile::NamedTempFile;

#[derive(Args)]
pub(crate) struct Import {
    /// Local Docker context to copy from (for example desktop-linux or orbstack)
    #[arg(long)]
    context: String,
    #[command(subcommand)]
    source: Source,
}

#[derive(Subcommand)]
enum Source {
    /// Copy one local image. Omit --tag for an untagged import by ID
    Image {
        image: String,
        /// Assign or replace this local Roka tag
        #[arg(short, long)]
        tag: Option<String>,
    },
    /// Copy an offline named volume to a new standalone volume
    Volume {
        name: String,
        /// Trusted local image with /bin/tar. Never pulled
        #[arg(long)]
        helper_image: String,
        /// New name in Roka (defaults to the source name)
        #[arg(long = "as")]
        destination: Option<String>,
    },
}

fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

struct Docker<'a> {
    context: &'a str,
}

impl Docker<'_> {
    fn command(&self, args: &[&str]) -> Process {
        let mut command = Process::new("docker");
        command
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            .args(["--context", self.context])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit());
        command
    }

    fn query(&self, args: &[&str]) -> Result<String> {
        let output = self
            .command(args)
            .output()
            .map_err(|e| format!("running docker for import: {e}"))?;
        if !output.status.success() {
            return Err(format!("docker {} failed for context '{}'", args[0], self.context).into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn export(&self, args: &[&str], archive: &NamedTempFile) -> Result<()> {
        let status = self
            .command(args)
            .stdout(archive.as_file().try_clone()?)
            .status()?;
        if !status.success() || archive.as_file().metadata()?.len() == 0 {
            return Err("Docker export failed or returned an empty archive".into());
        }
        Ok(())
    }

    fn offline_volume(&self, name: &str) -> Result<String> {
        let id = self.query(&[
            "volume",
            "inspect",
            "--format",
            "{{.Name}} {{.CreatedAt}}",
            "--",
            name,
        ])?;
        if id.split_whitespace().next() != Some(name) {
            return Err("unexpected Docker volume identity".into());
        }
        if !self
            .query(&["ps", "--quiet", "--filter", &format!("volume={name}")])?
            .is_empty()
        {
            return Err(
                format!("stop containers using Docker volume '{name}' before importing").into(),
            );
        }
        Ok(id)
    }
}

impl Import {
    pub(crate) fn prepare(self) -> Result<(Command, NamedTempFile)> {
        if !valid_name(&self.context) {
            return Err("expected a local Docker context name".into());
        }
        let docker = Docker {
            context: &self.context,
        };
        let endpoint = docker.query(&[
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
            "--",
            &self.context,
        ])?;
        if !endpoint.starts_with("unix:///") {
            return Err("import requires a local Unix socket Docker context".into());
        }
        let mut archive = NamedTempFile::new()?;
        let command = match self.source {
            Source::Image { image, tag } => {
                docker.export(&["image", "save", "--", &image], &archive)?;
                archive = image::normalize(archive)?;
                Command::Load {
                    input: archive.path().to_owned(),
                    tag,
                }
            }
            Source::Volume {
                name,
                helper_image,
                destination,
            } => {
                let target = destination.as_deref().unwrap_or(&name);
                if !valid_name(&name) || !valid_name(target) {
                    return Err("invalid source or destination volume name".into());
                }
                let image = docker.query(&[
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    "--",
                    &helper_image,
                ])?;
                if !image
                    .strip_prefix("sha256:")
                    .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err("invalid Docker helper image ID".into());
                }
                // Only run the user-selected, already present helper by ID.
                // Disable copy-up even for empty volumes and keep the archive
                // out of the source engine's container logs.
                let before = docker.offline_volume(&name)?;
                let mount = format!("type=volume,src={name},dst=/_data,readonly,volume-nocopy");
                docker.export(
                    &[
                        "run",
                        "--rm",
                        "--pull=never",
                        "--network=none",
                        "--read-only",
                        "--user=0:0",
                        "--log-driver=none",
                        "--cap-drop=ALL",
                        "--cap-add=DAC_OVERRIDE",
                        "--security-opt=no-new-privileges",
                        "--mount",
                        &mount,
                        "--entrypoint=/bin/tar",
                        &image,
                        "-cf",
                        "-",
                        "-C",
                        "/",
                        "_data",
                    ],
                    &archive,
                )?;
                if docker.offline_volume(&name)? != before {
                    return Err("source volume changed during export".into());
                }
                Command::Volume(VolumeCommand::Restore {
                    name: target.into(),
                    input: archive.path().to_owned(),
                })
            }
        };
        Ok((command, archive))
    }
}
