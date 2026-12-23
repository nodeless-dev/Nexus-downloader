use anyhow::{Context, Result, bail};
use std::{future::Future, sync::Arc};
use tokio::sync::{Semaphore, watch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Running,
    Paused,
    Cancelled,
}

pub async fn ready(control: &mut watch::Receiver<Command>) -> Result<()> {
    loop {
        let command = *control.borrow_and_update();
        match command {
            Command::Running => return Ok(()),
            Command::Cancelled => bail!("Cancelled"),
            Command::Paused => control.changed().await.context("Cancelled")?,
        }
    }
}

/// Keep the transfer future and its partial files alive while paused, but release
/// its queue slot. Child streams receive execution commands independently.
pub async fn managed<F>(
    slots: Arc<Semaphore>,
    mut requested: watch::Receiver<Command>,
    execution: watch::Sender<Command>,
    task: F,
) -> Result<()>
where
    F: Future<Output = Result<()>>,
{
    tokio::pin!(task);
    loop {
        let command = *requested.borrow_and_update();
        match command {
            Command::Cancelled => {
                let _ = execution.send(Command::Cancelled);
                return task.await;
            }
            Command::Paused => {
                let _ = execution.send(Command::Paused);
                requested.changed().await.context("Cancelled")?;
                continue;
            }
            Command::Running => {}
        }
        let slot = tokio::select! {
            slot = slots.clone().acquire_owned() => slot.context("Download queue stopped")?,
            changed = requested.changed() => { changed.context("Cancelled")?; continue; }
        };
        if *requested.borrow() != Command::Running {
            drop(slot);
            continue;
        }
        let _ = execution.send(Command::Running);
        tokio::select! {
            biased;
            result = &mut task => return result,
            changed = requested.changed() => { changed.context("Cancelled")?; }
        }
        let _ = execution.send(*requested.borrow());
        drop(slot);
    }
}
