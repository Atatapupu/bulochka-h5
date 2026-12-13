//! The actual Tao event loop must run on the process main thread.
#[path = "../src/window_host.rs"]
#[allow(dead_code)] // Other window commands are handled by the desktop binary.
mod window_host;

use pd_server::DesktopWindowHost;
use std::sync::{Arc, atomic::AtomicU64};
use std::time::{Duration, Instant};
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use window_host::{DesktopCommand, TaoWindowHost};

fn main() {
    let mut event_loop = EventLoopBuilder::<DesktopCommand>::with_user_event().build();
    let host = TaoWindowHost::new(
        event_loop.create_proxy(),
        Arc::new(AtomicU64::new(1.0_f64.to_bits())),
    );
    host.request_graceful_exit()
        .expect("TaoWindowHost should send the exit event");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_exit = false;
    event_loop.run_return(|event, _, control_flow| {
        if matches!(event, Event::UserEvent(DesktopCommand::RequestGracefulExit)) {
            saw_exit = true;
        }
        *control_flow = if saw_exit || Instant::now() >= deadline {
            ControlFlow::Exit
        } else {
            ControlFlow::WaitUntil(deadline)
        };
    });
    assert!(saw_exit, "Tao did not receive RequestGracefulExit");
    println!("Tao received RequestGracefulExit on the main thread");
}
