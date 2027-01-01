//! A driver needs nothing but `core`: this file has no other library in scope.
#![no_std]

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use amigo_radio::{
    Access, Applied, Clock, Db, Dbm, DelayNs, Duration, Frame, FrontEnd, FrontEndMode, Health,
    Hertz, Instant, LoraParams, NoFrontEnd, Radio, RadioConfig, RadioEvent, TxStart, Verdict,
};

/// The shape of a real driver: it takes its front end, clock and delay when created.
struct Driver<F, C, D> {
    front_end: F,
    clock: C,
    delay: D,
    sent_at: Option<Instant>,
}

impl<F: FrontEnd, C: Clock, D: DelayNs> Radio for Driver<F, C, D> {
    type Error = ();

    async fn wait(&mut self) {}

    async fn service(&mut self, _buf: &mut Frame) -> Result<RadioEvent, ()> {
        self.front_end.set_mode(FrontEndMode::Receive).await;
        Ok(self
            .sent_at
            .take()
            .map_or(RadioEvent::Idle, |_| RadioEvent::TxDone))
    }

    async fn configure(&mut self, c: &RadioConfig) -> Result<Applied, ()> {
        let power = c.power.min(self.front_end.max_output());
        let chip_power = self.front_end.chip_power(power);
        let fem_rx_gain = self.front_end.set_receive_gain(c.fem_rx_gain);
        Ok(Applied {
            power,
            chip_power,
            fem_rx_gain,
        })
    }

    async fn transmit(&mut self, _frame: &[u8], _access: Access) -> Result<TxStart, ()> {
        self.front_end.set_mode(FrontEndMode::Transmit).await;
        self.sent_at = Some(self.clock.now());
        Ok(TxStart::Started {
            airtime: Duration::ZERO,
        })
    }

    async fn arriving(&mut self) -> Result<bool, ()> {
        Ok(false)
    }

    async fn check(&mut self) -> Result<Health, ()> {
        let noise_floor = Some(Dbm::from_whole(-117) - self.front_end.receive_gain());
        Ok(Health {
            verdict: Verdict::Ok,
            noise_floor,
            device_errors: 0,
        })
    }

    async fn recalibrate(&mut self) -> Result<(), ()> {
        Ok(())
    }

    async fn reset(&mut self) -> Result<(), ()> {
        self.delay.delay_ms(1).await;
        Ok(())
    }

    async fn sleep(&mut self) -> Result<(), ()> {
        self.front_end.set_mode(FrontEndMode::Off).await;
        Ok(())
    }
}

struct Stopped;

impl Clock for Stopped {
    fn now(&self) -> Instant {
        Instant::from_micros(0)
    }
}

impl DelayNs for Stopped {
    async fn delay_ns(&mut self, _ns: u32) {}
}

async fn use_all(radio: &mut impl Radio<Error = ()>) -> Result<(), ()> {
    let config = RadioConfig {
        frequency: Hertz(869_618_000),
        lora: LoraParams {
            bandwidth: Hertz(62_500),
            sf: 8,
            cr: 5,
        },
        power: Dbm::from_whole(30),
        cad: false,
        int_thresh: 0,
        rx_boosted: true,
        fem_rx_gain: true,
        recalibrate_every: None,
    };
    let mut buf = Frame::new();
    radio.reset().await?;
    assert_eq!(radio.configure(&config).await?.power, Dbm::from_whole(22));
    radio.transmit(b"x", Access::IfClear).await?;
    radio.wait().await;
    assert_eq!(radio.service(&mut buf).await?, RadioEvent::TxDone);
    assert_eq!(
        radio.check().await?.noise_floor,
        Some(Dbm::from_whole(-117) - Db(0))
    );
    assert!(!radio.arriving().await?);
    radio.recalibrate().await?;
    radio.sleep().await
}

#[test]
fn trait_works_without_std() {
    let mut radio = Driver {
        front_end: NoFrontEnd,
        clock: Stopped,
        delay: Stopped,
        sent_at: None,
    };
    let done = pin!(use_all(&mut radio)).poll(&mut Context::from_waker(Waker::noop()));
    assert_eq!(done, Poll::Ready(Ok(())));
}
