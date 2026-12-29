use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use std::{io, process::ExitStatus};
use tokio::process::Command;

/// The group handle stays alive until both output streams and the exit status
/// have completed. A leader can exit while descendants still hold open pipes.
pub(super) struct Child {
    pub(super) handle: Box<dyn ChildWrapper>,
    tree: bool,
    finished: bool,
}

impl Child {
    pub(super) fn spawn(command: Command, tree: bool) -> io::Result<Self> {
        let mut command = CommandWrap::from(command);
        command.wrap(KillOnDrop);
        if tree {
            #[cfg(unix)]
            command.wrap(process_wrap::tokio::ProcessGroup::leader());
            #[cfg(windows)]
            command.wrap(process_wrap::tokio::JobObject);
            #[cfg(not(any(unix, windows)))]
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Managed process trees require Unix or Windows",
            ));
        }
        Ok(Self {
            handle: command.spawn()?,
            tree,
            finished: false,
        })
    }

    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.handle.wait().await
    }

    pub(super) fn completed(&mut self) {
        self.finished = true;
    }

    pub(super) fn start_kill(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        match self.handle.start_kill() {
            Ok(()) => (),
            Err(_) if self.handle.id().is_none() => (),
            Err(error) => return Err(error),
        }
        self.finished = true;
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // Tokio handles the direct child's kill-on-drop flag. A group signal
        // also covers descendants when the caller drops the capture future.
        if self.tree && !self.finished {
            let _ = self.start_kill();
        }
    }
}
