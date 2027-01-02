use crate::cli::FetchArgs;
use crate::config::ProjectContext;
use crate::engine::SkopeoEngine;
use crate::image_reference::ImageReference;
use crate::output::{self, multi_println};
use anyhow::{Result, bail};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

async fn fetch_single_image(
    engine: Arc<SkopeoEngine>,
    multi: Arc<MultiProgress>,
    semaphore: Arc<Semaphore>,
    name: String,
    reference: ImageReference,
    is_insecure: bool,
) -> Result<String> {
    let _permit = semaphore
        .acquire()
        .await
        .expect("semaphore is never closed");

    let pb = multi.add(ProgressBar::new_spinner());
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("{spinner:.blue} [{elapsed_precise}] {msg}")
            .unwrap(),
    );
    pb.set_message(format!("Fetching {}...", name));
    pb.enable_steady_tick(Duration::from_millis(100));

    match engine.fetch(&reference, is_insecure).await {
        Ok(digest) => {
            pb.finish_with_message(format!("{} fetched", name));

            let mut canonical = reference.clone();
            canonical.tag = None;
            canonical.digest = Some(digest);
            Ok(canonical.to_canonical_string())
        }
        Err(e) => {
            multi_println(&multi, format!("Error fetching {}:\n{:#}", name, e));
            pb.abandon_with_message(format!("{} failed", name));
            Err(e)
        }
    }
}

pub async fn run_fetch(
    engine: Arc<SkopeoEngine>,
    ctx: ProjectContext,
    args: FetchArgs,
) -> Result<()> {
    if ctx.lock.images.is_empty() {
        println!("No dependencies found in lock file. Run 'dull lock' first.");
        return Ok(());
    }

    let mut to_fetch = Vec::new();
    if args.images.is_empty() {
        for (name, reference) in ctx.lock.images.clone() {
            to_fetch.push((name, reference));
        }
    } else {
        for name in &args.images {
            if let Some(reference) = ctx.lock.images.get(name) {
                to_fetch.push((name.clone(), reference.clone()));
            } else {
                bail!("Image '{}' is not found in the lock file", name);
            }
        }
    }

    if to_fetch.is_empty() {
        println!("Nothing to fetch.");
        return Ok(());
    }

    let fetch_count = to_fetch.len();
    println!(
        "Fetching {} dependencies: {}",
        fetch_count,
        to_fetch
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    let concurrency = std::thread::available_parallelism().map_or(4, |n| n.get());
    let semaphore = Arc::new(Semaphore::new(concurrency));
    let multi = Arc::new(MultiProgress::new());
    let mut handles = Vec::new();

    for (name, reference) in to_fetch {
        let semaphore_clone = Arc::clone(&semaphore);
        let engine_clone = Arc::clone(&engine);
        let multi_clone = Arc::clone(&multi);
        let is_insecure = args.insecure;

        let name_for_result = name.clone();
        handles.push((
            name_for_result,
            tokio::spawn(async move {
                fetch_single_image(
                    engine_clone,
                    multi_clone,
                    semaphore_clone,
                    name,
                    reference,
                    is_insecure,
                )
                .await
            }),
        ));
    }

    let mut successes: Vec<String> = Vec::new();
    let mut failed_names: Vec<String> = Vec::new();

    for (name, handle) in handles {
        match handle.await {
            Ok(Ok(msg)) => successes.push(msg),
            Ok(Err(_)) | Err(_) => failed_names.push(name), // error body already printed; panics are shown by the panic hook
        }
    }

    output::finish_multi(multi);

    successes.sort();
    for msg in &successes {
        println!("+ {}", msg);
    }
    failed_names.sort();
    for name in &failed_names {
        println!("- {} failed", name);
    }

    if !failed_names.is_empty() {
        bail!("Fetching completed with errors");
    }

    println!("Fetched {} dependencies.", successes.len());

    Ok(())
}
