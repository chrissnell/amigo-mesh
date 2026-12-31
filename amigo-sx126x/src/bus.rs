//! Transfers to the chip, with its BUSY line.

use amigo_radio::{Clock, DelayNs, Duration, Instant};
use embedded_hal::digital::{InputPin, OutputPin};
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{Operation, SpiDevice};

use crate::{Error, cmd};

/// The longest BUSY that a working chip shows is 5 ms for the oscillator and a few
/// milliseconds to calibrate.
const BUSY_LIMIT: Duration = Duration::from_millis(20);
/// How long to poll BUSY without letting other tasks run. Most commands take less than
/// 130 µs, and a wake-up from warm sleep 340 µs (data sheet table 8-2).
const BUSY_POLLED: Duration = Duration::from_micros(500);
/// After that, the pause between two looks at BUSY.
const BUSY_PAUSE_US: u32 = 100;
/// BUSY rises up to 0.6 µs after a command (data sheet 8.3.1). Two ticks, because the
/// first may be nearly over.
const BUSY_RISES: Duration = Duration::from_micros(2);
/// How long the chip select must be low before the first clock when the chip sleeps
/// (data sheet table 8-1, t10).
const WAKE_NS: u32 = 100_000;

/// The chip's pins, apart from SPI.
#[derive(Clone, Copy, Debug)]
pub struct Pins<Reset, Busy, Dio1> {
    /// NRESET, low to reset.
    pub reset: Reset,
    /// BUSY, high while the chip cannot take a command.
    pub busy: Busy,
    /// DIO1, high when there is something to do.
    pub dio1: Dio1,
}

/// The chip's status byte. Data sheet table 13-76.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Receive,
    Other,
}

impl Status {
    pub const fn mode(self) -> Mode {
        match self.0 >> 4 & 0x07 {
            5 => Mode::Receive,
            _ => Mode::Other,
        }
    }

    /// No chip pulls the line, so every bit is the same. RadioLib: `SX126x.cpp:1476-1478`.
    const fn is_absent(self) -> bool {
        matches!(self.0, 0x00 | 0xFF)
    }

    /// Timeout, invalid, or failed. RadioLib: `SX126x.cpp:1469-1475`.
    const fn is_error(self) -> bool {
        matches!(self.0 & 0x0E, 0x06 | 0x08 | 0x0A)
    }
}

/// What the driver needs from the hardware. [`Bus`] is the only implementation; the
/// trait keeps its many type parameters out of the driver.
#[allow(
    async_fn_in_trait,
    reason = "one task owns the radio, so its futures need not be Send"
)]
pub trait Link {
    /// Sends a command, and asks the chip whether it carried it out.
    async fn command(&mut self, bytes: &[u8]) -> Result<(), Error>;
    /// Sends a command that reads. The answer replaces all but the first byte.
    async fn read<const N: usize>(&mut self, bytes: [u8; N]) -> Result<[u8; N], Error>;
    async fn write_buffer(&mut self, data: &[u8]) -> Result<(), Error>;
    async fn read_buffer(&mut self, offset: u8, data: &mut [u8]) -> Result<(), Error>;
    async fn status(&mut self) -> Result<Status, Error>;
    /// The chip answers nothing more until [`wake`](Self::wake) or a reset.
    async fn sleep(&mut self, warm: bool) -> Result<(), Error>;
    async fn wake(&mut self) -> Result<(), Error>;
    fn hold_in_reset(&mut self) -> Result<(), Error>;
    fn release_reset(&mut self) -> Result<(), Error>;
    fn dio1_is_high(&mut self) -> Result<bool, Error>;
    /// The one function that may be cancelled.
    async fn wait_dio1(&mut self) -> Result<(), Error>;
    async fn pause(&mut self, us: u32);
    fn now(&self) -> Instant;
}

/// The chip on its SPI device and pins.
///
/// SPI is mode 0, at most 16 MHz. The clock must count single microseconds.
pub struct Bus<Spi, Reset, Busy, Dio1, Delay, Time> {
    spi: Spi,
    pins: Pins<Reset, Busy, Dio1>,
    delay: Delay,
    clock: Time,
}

impl<Spi, Reset, Busy, Dio1, Delay, Time> Bus<Spi, Reset, Busy, Dio1, Delay, Time>
where
    Spi: SpiDevice,
    Reset: OutputPin,
    Busy: InputPin,
    Dio1: InputPin + Wait,
    Delay: DelayNs,
    Time: Clock,
{
    /// Joins the parts. Nothing is sent.
    pub fn new(spi: Spi, pins: Pins<Reset, Busy, Dio1>, delay: Delay, clock: Time) -> Self {
        Self {
            spi,
            pins,
            delay,
            clock,
        }
    }

    async fn wait_while_busy(&mut self) -> Result<(), Error> {
        let start = self.clock.now();
        loop {
            // The time first: a task that is resumed late must still see that BUSY has
            // fallen meanwhile.
            let waited = self.clock.now().since(start);
            if self.pins.busy.is_low().map_err(|_| Error::Pin)? {
                return Ok(());
            }
            if waited > BUSY_LIMIT {
                return Err(Error::Busy);
            }
            if waited > BUSY_POLLED {
                self.delay.delay_us(BUSY_PAUSE_US).await;
            } else {
                core::hint::spin_loop();
            }
        }
    }

    async fn transfer(&mut self, operations: &mut [Operation<'_, u8>]) -> Result<(), Error> {
        self.wait_while_busy().await?;
        self.spi
            .transaction(operations)
            .await
            .map_err(|_| Error::Spi)
    }

    /// Waits until the chip has carried out what it was just sent.
    async fn settle(&mut self) -> Result<(), Error> {
        let sent = self.clock.now();
        while self.clock.now().since(sent) < BUSY_RISES {
            core::hint::spin_loop();
        }
        self.wait_while_busy().await
    }

    /// The status that comes with a command is from before it. So this asks again.
    /// Stock does not.
    async fn confirm(&mut self, opcode: u8) -> Result<(), Error> {
        self.settle().await?;
        let status = self.status().await?;
        if status.is_error() {
            return Err(Error::Refused {
                opcode,
                status: status.0,
            });
        }
        Ok(())
    }
}

fn present(status: u8) -> Result<Status, Error> {
    let status = Status(status);
    if status.is_absent() {
        return Err(Error::NoChip);
    }
    Ok(status)
}

impl<Spi, Reset, Busy, Dio1, Delay, Time> Link for Bus<Spi, Reset, Busy, Dio1, Delay, Time>
where
    Spi: SpiDevice,
    Reset: OutputPin,
    Busy: InputPin,
    Dio1: InputPin + Wait,
    Delay: DelayNs,
    Time: Clock,
{
    async fn command(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.transfer(&mut [Operation::Write(bytes)]).await?;
        self.confirm(bytes.first().copied().unwrap_or_default())
            .await
    }

    async fn read<const N: usize>(&mut self, mut bytes: [u8; N]) -> Result<[u8; N], Error> {
        self.transfer(&mut [Operation::TransferInPlace(&mut bytes)])
            .await?;
        present(bytes.get(1).copied().unwrap_or_default())?;
        Ok(bytes)
    }

    async fn write_buffer(&mut self, data: &[u8]) -> Result<(), Error> {
        let header = cmd::WRITE_BUFFER;
        self.transfer(&mut [Operation::Write(&header), Operation::Write(data)])
            .await?;
        self.confirm(header[0]).await
    }

    async fn read_buffer(&mut self, offset: u8, data: &mut [u8]) -> Result<(), Error> {
        let mut header = cmd::read_buffer(offset);
        // What goes out while the data come in must be NOPs.
        data.fill(0);
        self.transfer(&mut [
            Operation::TransferInPlace(&mut header),
            Operation::TransferInPlace(data),
        ])
        .await?;
        present(header[1])?;
        Ok(())
    }

    async fn status(&mut self) -> Result<Status, Error> {
        let [_, status] = self.read(cmd::get_status()).await?;
        Ok(Status(status))
    }

    async fn sleep(&mut self, warm: bool) -> Result<(), Error> {
        self.transfer(&mut [Operation::Write(&cmd::set_sleep(warm))])
            .await?;
        // The chip must be left alone for 0.5 ms (data sheet 13.1.1), and BUSY stays
        // high from now on. RadioLib waits 1 ms, `SX126x_commands.cpp:61-62`.
        self.delay.delay_ms(1).await;
        Ok(())
    }

    async fn wake(&mut self) -> Result<(), Error> {
        self.spi
            .transaction(&mut [Operation::DelayNs(WAKE_NS), Operation::Write(&cmd::NOP)])
            .await
            .map_err(|_| Error::Spi)?;
        self.settle().await
    }

    fn hold_in_reset(&mut self) -> Result<(), Error> {
        self.pins.reset.set_low().map_err(|_| Error::Pin)
    }

    fn release_reset(&mut self) -> Result<(), Error> {
        self.pins.reset.set_high().map_err(|_| Error::Pin)
    }

    fn dio1_is_high(&mut self) -> Result<bool, Error> {
        self.pins.dio1.is_high().map_err(|_| Error::Pin)
    }

    async fn wait_dio1(&mut self) -> Result<(), Error> {
        self.pins.dio1.wait_for_high().await.map_err(|_| Error::Pin)
    }

    async fn pause(&mut self, us: u32) {
        self.delay.delay_us(us).await;
    }

    fn now(&self) -> Instant {
        self.clock.now()
    }
}
