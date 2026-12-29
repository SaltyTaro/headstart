//! What a machine does first as it goes on from a point it is held still
//! for, done once ahead of that, so that the host module notes what it takes
//! and that is saved ahead of all else: it runs a command.
//!
//! What a machine touched since it started says little of that. The module
//! keeps the first pages only, and hears nothing of a page that is mapped
//! already; and a command takes others each time, those the guest's kernel
//! got back last, as it gives these out again first.

use std::time::Duration;

use anyhow::Context;
use prost::Message;
use virtax_init_proto::init;
use virtax_vmm as vmm;

use crate::vmm::Orders;

const EXEC: &str = "/virtax.init.Init/Exec";

/// It does nothing, and nearly every machine has it. In one that has not, the
/// process that was to run it takes nearly as much before it fails.
const COMMAND: &str = "true";

/// How often it runs at once. The guest's kernel keeps the pages apart that
/// each processor got back last, so one run shows too few of them; and the
/// more are shown, the less whatever a machine runs first has to wait for,
/// this command or another. Machines of two and of four processors gained
/// from the second and still from the eighth.
const AT_ONCE: usize = 8;

/// How long the machine may take for it: one that is too busy is held still
/// without.
const PATIENCE: Duration = Duration::from_millis(500);

/// Has the machine run [`COMMAND`] [`AT_ONCE`] times, and waits until all of
/// them are done.
pub(super) async fn run(orders: &Orders) -> anyhow::Result<()> {
    let mut running = tokio::task::JoinSet::new();
    for _ in 0..AT_ONCE {
        running.spawn(command(orders.clone()));
    }
    let done = async {
        while let Some(ended) = running.join_next().await {
            ended??;
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(PATIENCE, done)
        .await
        .with_context(|| format!("it took longer than {PATIENCE:?}"))?
}

async fn command(mut orders: Orders) -> anyhow::Result<()> {
    let asked = init::ExecRequest {
        command: vec![COMMAND.to_owned()],
        ..init::ExecRequest::default()
    };
    let said = tokio_stream::iter([vmm::CallRequest {
        method: EXEC.to_owned(),
        said: Some(vmm::Characters {
            bytes: asked.encode_to_vec(),
        }),
    }]);
    let answer = orders.call(said).await?.into_inner();
    crate::inside::gathered(answer, || format!("what {COMMAND} wrote")).await?;
    Ok(())
}
