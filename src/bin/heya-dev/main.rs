#[cfg(unix)]
mod config;
#[cfg(unix)]
mod supervisor;

#[cfg(unix)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;
    use config::{Args, Launch, Service};
    use std::os::unix::process::CommandExt;
    use tokio::signal::unix::{SignalKind, signal};

    let args = Args::parse();
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut child = None;
    let result = tokio::select! {
        result = async {
            let launch = Launch::configure(args).await?;
            if let Some(fixed) = &launch.fixed {
                if launch.service == Service::MetadataRun {
                    return Err(launch.application(fixed).into_std().exec().into());
                }
                return supervisor::keep(&launch, &fixed.canonicalize()?, &mut child).await;
            }
            let binary = launch.binary().await?;
            if matches!(launch.service, Service::MetadataOnce | Service::MetadataRun) {
                anyhow::ensure!(supervisor::build(&launch).await?, "Metadata build failed");
                return Err(launch.application(&binary).into_std().exec().into());
            }
            supervisor::watch(&launch, &binary, &mut child).await
        } => result,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
    };
    if let Some(mut child) = child {
        child.stop().await?;
    }
    result
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("The Heya development supervisor requires a Unix host.");
    std::process::ExitCode::FAILURE
}
