mod app;
mod catalog;
mod credentials;
mod device;
mod live;
mod rpc;

pub fn run() {
    base::daemon::run::<app::App, _>();
}
