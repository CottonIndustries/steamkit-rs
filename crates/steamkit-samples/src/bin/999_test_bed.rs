//! A test bed for capturing packets with nethook, to be turned into tests
//! later.

use std::sync::Arc;

use anyhow::Result;
use steamkit::base::generated::steam_language::EResult;
use steamkit::steam::handlers::steam_apps::steam_apps::{PICSRequest, SteamApps};
use steamkit::steam::handlers::steam_user::callbacks::LoggedOnCallback;
use steamkit::steam::handlers::steam_user::steam_user::SteamUser;
use steamkit::steam::steam_client::callbacks::{ConnectedCallback, DisconnectedCallback};
use steamkit::steam::steam_client::steam_client::SteamClient;
use steamkit::util::debug_network_listener::NetHookNetworkListener;
use tokio_util::sync::CancellationToken;

/// The command-line flag that opts in to the NetHook packet dumper.
const NETHOOK_FLAG: &str = "--nethook";

/// Whether the NetHook packet dumper is enabled for the given arguments.
fn dumper_enabled(args: impl Iterator<Item = String>) -> bool {
    args.into_iter().any(|arg| arg == NETHOOK_FLAG)
}

/// Logs on to Steam anonymously and requests some product information.
#[tokio::main]
async fn main() -> Result<()> {
    let steam_client = SteamClient::new();
    let cancellation = CancellationToken::new();

    if dumper_enabled(std::env::args()) {
        println!(
            "NetHook packet dumper enabled ({NETHOOK_FLAG}): dumps are written in plaintext next \
             to the executable and can contain credentials such as passwords or access tokens. \
             On Unix the dump directory is created owner-only (0700) and each dump file \
             owner-only (0600); dumps are never deleted automatically."
        );
        steam_client.set_debug_network_listener(Some(Arc::new(NetHookNetworkListener::new(None)?)));
    } else {
        println!(
            "NetHook packet dumper disabled; pass {NETHOOK_FLAG} to enable plaintext packet dumps \
             (may contain credentials)."
        );
    }

    let steam_user = steam_client.get_required_handler::<SteamUser>()?;
    let steam_apps = steam_client.get_required_handler::<SteamApps>()?;

    {
        let steam_user = steam_user.clone();

        steam_client.subscribe::<ConnectedCallback>(Box::new(move |_callback| {
            println!("Connected to Steam! Logging in...");

            let _ = steam_user.log_on_anonymous();
        }));
    }

    {
        let cancellation = cancellation.clone();

        steam_client.subscribe::<DisconnectedCallback>(Box::new(move |_callback| {
            println!("Disconnected from Steam");

            cancellation.cancel();
        }));
    }

    {
        let steam_apps = steam_apps.clone();
        let steam_user = steam_user.clone();
        let cancellation = cancellation.clone();

        steam_client.subscribe::<LoggedOnCallback>(Box::new(move |callback| {
            if callback.result() != EResult::OK {
                println!("Unable to logon to Steam: {:?}", callback.result());
                cancellation.cancel();
                return;
            }

            println!("Successfully logged on!");

            let steam_apps = steam_apps.clone();
            let steam_user = steam_user.clone();

            tokio::spawn(async move {
                let request = PICSRequest::new(480, 0);

                if let Err(error) = steam_apps
                    .pics_get_product_info(Some(&request), None, false)
                    .await
                {
                    eprintln!("Unable to request the product info: {error}");
                }

                if let Err(error) = steam_apps
                    .pics_get_product_info(Some(&request), None, true)
                    .await
                {
                    eprintln!("Unable to request the product info: {error}");
                }

                let _ = steam_user.log_off();
            });
        }));
    }

    println!("Connecting to Steam...");

    steam_client.connect(None)?;

    while !cancellation.is_cancelled() {
        match steam_client
            .wait_for_callback_async(cancellation.clone())
            .await
        {
            Ok(callback) => steam_client.callback_manager().dispatch(callback),
            Err(_) => break,
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> std::vec::IntoIter<String> {
        values
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn dumper_enabled_accepts_the_nethook_flag() {
        assert!(dumper_enabled(args(&["999_test_bed", "--nethook"])));
        assert!(dumper_enabled(args(&["--nethook"])));
    }

    #[test]
    fn dumper_enabled_rejects_missing_or_unrelated_flags() {
        assert!(!dumper_enabled(args(&["999_test_bed"])));
        assert!(!dumper_enabled(args(&["999_test_bed", "--no-nethook"])));
        assert!(!dumper_enabled(args(&["999_test_bed", "--dump-nethook"])));
    }
}
