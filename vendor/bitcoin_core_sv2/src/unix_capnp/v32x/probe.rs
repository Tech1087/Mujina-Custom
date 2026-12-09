//! Tell a Bitcoin Core v32+ node from an older one before mining to it.
//!
//! Added in Mujina's vendored copy. Core v32 moved `submitSolution` to method
//! @10; a client on the wrong schema still gets templates, but every block it
//! finds is refused. Asking for `Mining.getTransactionsByTxID` (@8), which
//! only v32+ implements, settles which schema the node speaks. The request
//! carries an empty list: a read-only lookup of nothing.

use bitcoin_capnp_types::{
    capnp,
    capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty},
    init_capnp::init::Client as InitIpcClient,
    mining_capnp::mining::Client as MiningIpcClient,
    proxy_capnp::thread::Client as ThreadIpcClient,
};
use bitcoin_capnp_types_v32 as bitcoin_capnp_types;
use std::path::Path;
use tokio::net::UnixStream;
use tokio_util::compat::*;

/// `Ok(true)` if the node implements the v32 mining interface, `Ok(false)` if
/// it is older (the method is unimplemented). Must run inside a
/// `tokio::task::LocalSet`, like the rest of this module.
pub async fn has_v32_mining_interface<P: AsRef<Path>>(socket: P) -> Result<bool, String> {
    let stream = UnixStream::connect(socket.as_ref())
        .await
        .map_err(|e| format!("cannot connect to {}: {e}", socket.as_ref().display()))?;
    let (reader, writer) = stream.into_split();
    let network = Box::new(twoparty::VatNetwork::new(
        reader.compat(),
        writer.compat_write(),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let mut rpc_system = RpcSystem::new(network, None);
    let init: InitIpcClient = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
    let disconnector = rpc_system.get_disconnector();
    tokio::task::spawn_local(rpc_system);

    let result = async {
        let construct = init.construct_request().send().promise.await?;
        let thread_map = construct.get()?.get_thread_map()?;
        let thread_resp = thread_map.make_thread_request().send().promise.await?;
        let thread: ThreadIpcClient = thread_resp.get()?.get_result()?;

        let mut mining_req = init.make_mining_request();
        mining_req.get().get_context()?.set_thread(thread.clone());
        let mining_resp = mining_req.send().promise.await?;
        let mining: MiningIpcClient = mining_resp.get()?.get_result()?;

        let mut probe = mining.get_transactions_by_tx_i_d_request();
        probe.get().get_context()?.set_thread(thread);
        probe.get().init_txids(0);
        match probe.send().promise.await {
            Ok(_) => Ok(true),
            Err(e) if e.kind == capnp::ErrorKind::Unimplemented => Ok(false),
            Err(e) => Err(e),
        }
    }
    .await
    .map_err(|e: capnp::Error| e.to_string());

    let _ = disconnector.await;
    result
}
