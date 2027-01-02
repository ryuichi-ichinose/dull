use crate::config::ProjectContext;
use crate::engine::{ChildGuard, run_checked};
use crate::image_reference::ImageReference;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;

#[derive(Debug)]
pub struct RegistryAuth<'a> {
    pub username: Option<&'a str>,
    pub password: Option<&'a str>,
}

pub struct SkopeoEngine {
    pub ctx: ProjectContext,
}

impl SkopeoEngine {
    pub fn new(ctx: ProjectContext) -> Result<Self> {
        if std::process::Command::new("skopeo")
            .arg("--version")
            .output()
            .is_err()
        {
            bail!("'skopeo' command not found; install it first");
        }
        if !ctx.paths.storage_conf.exists() {
            bail!("Storage not configured; run 'dull init' and 'dull venv' first");
        }
        Ok(Self { ctx })
    }

    fn command(&self) -> TokioCommand {
        let mut cmd = TokioCommand::new("skopeo");
        cmd.env("CONTAINERS_STORAGE_CONF", &self.ctx.paths.storage_conf)
            .env("TMPDIR", &self.ctx.paths.tmp_dir);
        let parent_pid = std::process::id() as libc::pid_t;
        unsafe {
            cmd.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() != parent_pid {
                    libc::raise(libc::SIGTERM);
                }
                Ok(())
            });
        }
        cmd
    }

    pub async fn login(
        &self,
        registry_url: &str,
        auth: &RegistryAuth<'_>,
        insecure: bool,
    ) -> Result<()> {
        let mut cmd = self.command();
        cmd.arg("login");

        if let Some(u) = auth.username {
            cmd.arg("-u").arg(u);
        }
        if auth.password.is_some() {
            cmd.arg("--password-stdin");
        }
        if insecure {
            cmd.arg("--tls-verify=false");
        }
        cmd.arg(registry_url);

        let stdin_mode = if auth.password.is_some() {
            Stdio::piped()
        } else {
            Stdio::inherit()
        };

        let mut child = cmd
            .stdin(stdin_mode)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .context("Failed to run skopeo")?;

        let guard = ChildGuard::new(&child);

        if let Some(password) = auth.password {
            let mut stdin = child.stdin.take().expect("stdin was piped");
            stdin.write_all(password.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            drop(stdin);
        }

        let status = child.wait().await?;
        if let Some(guard) = guard {
            guard.disarm();
        }

        if !status.success() {
            bail!("Login failed");
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn push(
        &self,
        source: &ImageReference,
        destination: &ImageReference,
        insecure: bool,
        sign_by: Option<&str>,
        sign_by_sigstore_private_key: Option<&Path>,
        sign_passphrase_file: Option<&Path>,
        interactive: bool,
    ) -> Result<String> {
        let digest_file = NamedTempFile::new_in(&self.ctx.paths.tmp_dir)?;

        let src_str = source.storage_full_url();
        let dest_str = destination.docker_tag_url();

        let mut cmd = self.command();
        cmd.arg("copy");

        if insecure {
            cmd.arg("--dest-tls-verify=false");
        }
        if let Some(key_id) = sign_by {
            cmd.arg("--sign-by").arg(key_id);
        }
        if let Some(key_path) = sign_by_sigstore_private_key {
            cmd.arg("--sign-by-sigstore-private-key").arg(key_path);
        }
        if let Some(pass_file) = sign_passphrase_file {
            cmd.arg("--sign-passphrase-file").arg(pass_file);
        }

        cmd.arg("--digestfile")
            .arg(digest_file.path())
            .arg(&src_str)
            .arg(&dest_str);

        if interactive {
            // Needed for loopback-pinentry setups, where gpg-agent reads the
            // passphrase from our own stdin instead of talking to a pinentry.
            let mut child = cmd
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()
                .context("Failed to run skopeo")?;

            let guard = ChildGuard::new(&child);
            let status = child.wait().await?;
            if let Some(guard) = guard {
                guard.disarm();
            }

            if !status.success() {
                bail!("Failed to push image from {} to {}", src_str, dest_str);
            }
        } else {
            run_checked(
                cmd,
                &format!("Failed to push image from {} to {}", src_str, dest_str),
            )
            .await?;
        }

        Ok(fs::read_to_string(digest_file.path())?.trim().to_string())
    }

    pub async fn fetch(&self, reference: &ImageReference, insecure: bool) -> Result<String> {
        let src_str = reference.docker_canonical_url();
        let dest_str = reference.storage_tag_url();

        let digest_file = NamedTempFile::new_in(&self.ctx.paths.tmp_dir)?;

        let mut cmd = self.command();
        cmd.arg("copy");

        if insecure {
            cmd.arg("--src-tls-verify=false");
        }

        cmd.arg("--digestfile")
            .arg(digest_file.path())
            .arg(&src_str)
            .arg(&dest_str);

        run_checked(
            cmd,
            &format!("Failed to fetch image from {} to {}", src_str, dest_str),
        )
        .await?;

        Ok(fs::read_to_string(digest_file.path())?.trim().to_string())
    }

    pub async fn export_to_oci(
        &self,
        local_reference: &ImageReference,
        dest_dir: &Path,
    ) -> Result<()> {
        let src = local_reference.storage_full_url();
        let dest = format!("oci:{}", dest_dir.display());

        let mut cmd = self.command();
        cmd.arg("copy").arg(&src).arg(&dest);

        run_checked(cmd, "Failed to export to OCI format").await?;

        Ok(())
    }

    pub async fn inspect_remote(
        &self,
        reference: &ImageReference,
        insecure: bool,
    ) -> Result<Option<ImageReference>> {
        let dest_str = reference.docker_tag_url();
        let mut cmd = self.command();
        cmd.arg("inspect").arg("--raw");

        if insecure {
            cmd.arg("--tls-verify=false");
        }

        cmd.arg(&dest_str);

        let output = run_checked(cmd, "Failed to inspect remote registry").await?;

        let mut temp_file = NamedTempFile::new_in(&self.ctx.paths.tmp_dir)?;
        temp_file.write_all(&output.stdout)?;

        let mut digest_cmd = self.command();
        digest_cmd.arg("manifest-digest").arg(temp_file.path());

        let digest_output = run_checked(
            digest_cmd,
            "Failed to calculate manifest digest using skopeo",
        )
        .await?;

        let digest_str = String::from_utf8_lossy(&digest_output.stdout)
            .trim()
            .to_string();

        let mut remote_ref = reference.clone();
        remote_ref.digest = Some(digest_str);

        Ok(Some(remote_ref))
    }
}
