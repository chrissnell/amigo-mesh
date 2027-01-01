//! The channel scan before sending.

use amigo_radio::Duration;
use amigo_radio::FrontEnd;
use amigo_radio::airtime::symbol_time;

use crate::bus::Link;
use crate::config::ChipSettings;
use crate::regs::irq;
use crate::{Error, PowerSwitch, State, Sx126x, cmd};

/// Added to the 4 symbols of a scan. RadioLib waits without a limit
/// (`SX126x.cpp:433-436`).
const MARGIN: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Free,
    /// A LoRa signal, or no result at all, which stock treats alike
    /// (`RadioLibWrappers.cpp:212`).
    Busy,
}

impl<L: Link, F: FrontEnd, P: PowerSwitch> Sx126x<L, F, P> {
    /// Scans for 4 symbols, and leaves the chip in standby with its flags still up. The
    /// caller starts to receive or to send, and both clear them.
    /// RadioLib: `SX126x.cpp:592-635`.
    pub(crate) async fn scan(&mut self, settings: &ChipSettings) -> Result<Scan, Error> {
        self.state = State::Scanning;
        self.link.command(&cmd::set_standby_rc()).await?;
        self.link
            .command(&cmd::set_cad_params(settings.lora.sf))
            .await?;
        self.link
            .command(&cmd::set_dio_irq(irq::SCAN, irq::SCAN))
            .await?;
        self.link.command(&cmd::clear_irq(irq::ALL)).await?;
        self.link.command(&cmd::set_cad()).await?;

        let symbol = symbol_time(&settings.lora);
        let limit = symbol * 4 + MARGIN;
        let pause = u32::try_from(symbol.as_micros() / 4).unwrap_or(u32::MAX);
        let start = self.link.now();
        loop {
            // The time first, for a task that is resumed late.
            let late = self.link.now().since(start) > limit;
            if self.link.dio1_is_high()? || late {
                break;
            }
            self.link.pause(pause.clamp(100, 5_000)).await;
        }
        let flags = self.flags().await? & irq::SCAN;
        Ok(if flags == irq::CAD_DONE {
            Scan::Free
        } else {
            Scan::Busy
        })
    }
}
