#[macro_use]
extern crate tracing;

use clap::Parser;
use cloudflare_dns_operator::{
    context,
    dns::cloudflare::{
        is_cloudflare_rate_limit,
        CloudflareApi,
    },
    dns_check,
    reconcile::{
        self,
        ReconcileError,
    },
    resources,
    services,
};
use context::Context;
use eyre::Result;
use futures::StreamExt as _;
use k8s_openapi::api::core::v1::Service;
use kube::{
    runtime::{
        controller::Action,
        finalizer,
        finalizer::Event,
        watcher,
        Controller,
    },
    Api,
    CustomResourceExt as _,
    Resource as _,
};
use std::{
    sync::Arc,
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Parser)]
#[command(version, about)]
enum Args {
    Crds,
    Controller(ArgsController),
    ListZones(ArgsController),
}

#[derive(Parser)]
struct ArgsController {
    #[clap(long, env = "CLOUDFLARE_API_TOKEN", help = "Cloudflare API token")]
    cloudflare_api_token: String,

    #[clap(
        long = "dns-check",
        env = "CHECK_DNS_RESOLUTION",
        help = "Do active DNS checks by querying 1.1.1.1? If not set, DNS check is disabled",
        value_parser = humantime::parse_duration
    )]
    dns_checks: Option<Duration>,

    #[clap(
        long,
        env = "NAMESERVER_FOR_DNS_CHECK",
        help = "Nameserver host or IP (with optional :port, default 53) for DNS checks; use an authoritative Cloudflare nameserver to avoid negative caching",
        default_value = "1.1.1.1:53"
    )]
    nameserver: dns_check::Nameserver,
}

#[tokio::main]
async fn main() -> Result<()> {
    color_eyre::install().expect("color_eyre init");
    tracing_subscriber::fmt::init();

    match Args::parse() {
        Args::Crds => {
            let yaml = serde_yaml::to_string(&resources::CloudflareDNSRecord::crd()).expect("Failed to serialize CRD");
            print!("{yaml}")
        }
        Args::Controller(args) => {
            run_controller(args).await?;
        }
        Args::ListZones(args) => {
            let cloudflare_api = CloudflareApi::new(args.cloudflare_api_token);
            let zones = cloudflare_api.list_zones().await?;
            dbg!(zones);
        }
    }

    Ok(())
}

async fn run_controller(
    ArgsController {
        cloudflare_api_token,
        dns_checks,
        nameserver,
    }: ArgsController,
) -> Result<(), ReconcileError> {
    let client = kube::Client::try_default().await?;

    let dns_resources = Api::<resources::CloudflareDNSRecord>::all(client.clone());

    let (dns_check_tx, dns_check_rx) = mpsc::channel(64);

    let cloudflare_api = CloudflareApi::new(cloudflare_api_token);

    let context = Arc::new(Context {
        client: client.clone(),
        cloudflare_api,
        do_dns_check: dns_checks.is_some(),
        dns_check_tx,
        dns_lookup_success: Default::default(),
        reconcile_lock: Default::default(),
    });

    let dns_change = dns_check::start_dns_check(
        context.clone(),
        dns_check_rx,
        dns_checks,
        nameserver,
        dns_check::DEFAULT_PENDING_RETRY_INTERVAL,
        dns_check::DEFAULT_PENDING_RETRY_CAP,
    );

    info!("Starting controller");

    let controller = Controller::new(dns_resources, Default::default());
    let records = controller.store();

    controller
        // when a service changes, e.g. gets a new public ip, reconcile the records whose content comes from it
        .watches(Api::<Service>::all(client), watcher::Config::default(), move |svc| {
            services::records_using_service(&svc, &records.state())
        })
        .reconcile_on(dns_change)
        .shutdown_on_signal()
        .run(reconcile, error_policy, context)
        .for_each(|msg| async move { info!("Reconciled: {:?}", msg) })
        .await;

    info!("Controller stopped");

    Ok(())
}

async fn reconcile(
    resource: Arc<resources::CloudflareDNSRecord>,
    ctx: Arc<Context>,
) -> Result<Action, finalizer::Error<ReconcileError>> {
    let ns = resource.meta().namespace.as_deref().unwrap_or("default");
    let api: Api<resources::CloudflareDNSRecord> = Api::namespaced(ctx.client.clone(), ns);

    finalizer(&api, "dns.cloudflare.com/delete-dns-record", resource, |event| async {
        match event {
            Event::Apply(server) => {
                if let Err(err) = reconcile::apply(server, ctx.clone()).await {
                    match err {
                        reconcile::ReconcileError::Kube(kube::Error::Api(err)) if err.code == 409 => {
                            warn!("Conflict when reconciling object: {err}");
                        }
                        reconcile::ReconcileError::Kube(kube::Error::Api(err)) if err.code == 404 => {
                            warn!("Object not found when reconciling object: {err}");
                        }
                        err => {
                            return Err(err);
                        }
                    }
                }
            }
            Event::Cleanup(server) => {
                // Never swallow errors during cleanup: returning Ok drops the finalizer.
                reconcile::cleanup(server, ctx.clone()).await?;
            }
        }

        Ok(Action::requeue(Duration::from_secs(60)))
    })
    .await
}

fn error_policy(
    _object: Arc<resources::CloudflareDNSRecord>,
    err: &finalizer::Error<ReconcileError>,
    _ctx: Arc<Context>,
) -> Action {
    error!("Error reconciling: {:?}", err);

    let is_rate_limit = match err {
        finalizer::Error::CleanupFailed(ReconcileError::Other(report))
        | finalizer::Error::ApplyFailed(ReconcileError::Other(report)) => is_cloudflare_rate_limit(report),
        _ => false,
    };

    Action::requeue(Duration::from_secs(if is_rate_limit { 5 * 60 } else { 60 }))
}
