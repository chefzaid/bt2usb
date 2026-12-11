//! GPIO button input with async debouncing.
//!
//! Three physical buttons (active-low with internal pull-up):
//!   - UP     - open Saved devices / navigate up
//!   - DOWN   - navigate down / disconnect from Connected / dismiss Error
//!   - SELECT - start scan / connect / confirm / dismiss notices
//!
//! Each button runs [`task`], which waits for a GPIO edge, debounces it, and
//! pushes a [`ButtonEvent`] into the shared channel read by [`receive`].

use crate::config::BUTTON_DEBOUNCE_MS;
use crate::ui::ButtonEvent;
use defmt::info;
use embassy_nrf::gpio::{AnyPin, Input, Pull};
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Timer};

/// Button press events -> UI loop.
static CHANNEL: Channel<CriticalSectionRawMutex, ButtonEvent, 4> = Channel::new();

/// Wait for the next debounced button press from any button task.
pub async fn receive() -> ButtonEvent {
    CHANNEL.receive().await
}

/// Per-button debounced GPIO watcher (UP, DOWN, SELECT).
///
/// Waits for the pin to go low (pressed), debounces, sends the event,
/// then waits for release before repeating.
#[embassy_executor::task(pool_size = 3)]
pub async fn task(pin: Peri<'static, AnyPin>, event: ButtonEvent) -> ! {
    let mut btn = Input::new(pin, Pull::Up);

    loop {
        // Level waits also handle a button already pressed at startup, or a
        // transition that occurred while this task was sending an event.
        btn.wait_for_low().await;

        // Debounce: wait and re-check.
        Timer::after(Duration::from_millis(BUTTON_DEBOUNCE_MS)).await;

        if btn.is_low() {
            info!("Button: {}", event);
            CHANNEL.send(event).await;

            // Require a stable released level before re-arming. A release
            // during channel backpressure must not require another edge.
            loop {
                btn.wait_for_high().await;
                Timer::after(Duration::from_millis(BUTTON_DEBOUNCE_MS)).await;
                if btn.is_high() {
                    break;
                }
            }
        }
    }
}
