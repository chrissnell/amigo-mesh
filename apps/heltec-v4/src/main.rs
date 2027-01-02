//! Firmware for the Heltec WiFi LoRa 32 V4.

#![no_std]
#![no_main]

#[cfg(not(any(feature = "v4", feature = "v4-r8")))]
compile_error!("choose the board: enable the feature `v4` or `v4-r8`");
#[cfg(all(feature = "v4", feature = "v4-r8"))]
compile_error!("the features `v4` and `v4-r8` cannot be used together: some pins differ");

mod answers;
mod battery;
mod board;
mod config;
mod trial;

use core::panic::PanicInfo;

use amigo_core::event::BoardState;
use amigo_core::{EpochSecs, NodeConfig};
use amigo_mesh::apps::MeshSide;
use amigo_mesh::console::{Console, Log};
use amigo_mesh::handle::{AppResources, Kv, Mesh};
use amigo_mesh::radio_task::EmbassyTime;
use amigo_mesh::rng;
use amigo_mesh::start::{
    BoardCell, Boot, Esp32S3, IntoRadio, MeshRunner, RadioRunner, Resources, Setup, after_panic,
    start, store_ranges,
};
use amigo_mesh::storage::driver::EspFlash;
use amigo_mesh::storage::layout::{Layout, Partition, TableEntry};
use amigo_mesh::storage::record::MAX_ADDRESSES;
use amigo_mesh::watchdog::AppBeat;
use amigo_radio::Clock;
use battery::Battery;
use board::{BoardRadio, ChipPeripherals, FrontEndPeripherals, RadioParts};
use config::Build;
use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp_backtrace::Backtrace;
use esp_bootloader_esp_idf::partitions::{PARTITION_TABLE_MAX_LEN, read_partition_table};
use esp_hal::Async;
use esp_hal::clock::CpuClock;
use esp_hal::flash::{self, Flash};
use esp_hal::interrupt::Priority;
use esp_hal::peripherals::FROM_CPU_INTR3;
use esp_hal::system::Cpu;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::usb::usb_serial_jtag::{self, UsbSerialJtag, UsbSerialJtagRx, UsbSerialJtagTx};
use esp_println::println;
use esp_rtos::embassy::{Executor, InterruptExecutor};
use esp_rtos::thread::{Stack, ThreadSpawner};
use static_cell::{ConstStaticCell, StaticCell};
use trial::{Acceptance, NodeFlash, RadioBefore, Trial, Verdict};

esp_bootloader_esp_idf::esp_app_desc!();

const CONFIG: NodeConfig = config::node(Build {
    version: env!("CARGO_PKG_VERSION"),
    board: if cfg!(feature = "v4-r8") {
        "Heltec V4-R8"
    } else {
        "Heltec V4"
    },
    date: env!("BUILD_DATE"),
    time: EpochSecs(match u32::from_str_radix(env!("BUILD_TIME"), 10) {
        Ok(time) => time,
        Err(_) => panic!("the build time is not a number"),
    }),
});

/// Checking a signature takes 9 KB of it.
const MESH_STACK: usize = 48 * 1024;
/// The first look at the stacks, when the node has done some of everything, and the later ones.
const STACKS_FIRST: Duration = Duration::from_secs(5 * 60);
const STACKS_EVERY: Duration = Duration::from_secs(60 * 60);
/// For the node to save everything and restart.
const REFUSE_LIMIT: Duration = Duration::from_secs(30);
const BATTERY_EVERY: Duration = Duration::from_secs(60);

type FlashOfNode = NodeFlash<EspFlash<'static>>;
type NodeSetup = Setup<RadioParts, FlashOfNode, EmbassyTime, Esp32S3, &'static AppMemory>;
type NodeMemory = Resources<FlashOfNode>;
/// One subscription and one send are used. The rest is room for another application.
type AppMemory = AppResources<2, 4, 2>;

static NODE: ConstStaticCell<NodeMemory> = ConstStaticCell::new(NodeMemory::new());
static APPS: AppMemory = AppMemory::new();
static LOG: Log = Log::new(CONFIG);
static ACCEPTANCE: Acceptance = Acceptance::new();

/// Restarts, so that a new image that fails is not kept.
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let addresses = || {
        let trace = Backtrace::capture();
        let frames = trace.frames().iter().take(MAX_ADDRESSES);
        frames.map(|frame| frame.program_counter() as u32).collect()
    };
    after_panic(info, &CONFIG, addresses, |addresses| {
        println!("\n{info}");
        for address in addresses {
            println!("  called from {address:#x}");
        }
    })
}

impl IntoRadio for RadioParts {
    type Radio = BoardRadio;

    fn into_radio(self) -> BoardRadio {
        Self::into_radio(self)
    }
}

// ---- Tasks ----

#[embassy_executor::task]
async fn run_radio(runner: RadioRunner<RadioParts, EmbassyTime>) {
    runner.run().await
}

#[embassy_executor::task]
fn run_mesh(
    runner: MeshRunner<MeshSide, FlashOfNode, EmbassyTime, Esp32S3, 200, 400>,
) -> impl Future<Output = !> {
    // Not an `async fn`, which would keep a second copy of the runner.
    runner.run()
}

type Input = UsbSerialJtagRx<'static, Async>;
type Output = UsbSerialJtagTx<'static, Async>;

#[embassy_executor::task]
async fn run_console(console: Console<'static, Input, Output, EmbassyTime>) {
    console.run().await
}

#[embassy_executor::task]
async fn run_answers(mesh: Mesh) {
    // It only returns if there is no room for its subscription, and this program has no other.
    if let Err(error) = answers::run(mesh).await {
        panic!("{error}");
    }
}

#[embassy_executor::task]
async fn run_battery(mut battery: Battery, board: &'static BoardCell) {
    loop {
        board.set_state(BoardState {
            battery_millivolts: battery.read().await,
            ..BoardState::default()
        });
        Timer::after(BATTERY_EVERY).await;
    }
}

/// Looks how much of the stacks was never used. It runs in the thread of the lowest priority, so
/// everything else goes on meanwhile.
#[embassy_executor::task]
async fn run_stacks() {
    Timer::after(STACKS_FIRST).await;
    loop {
        LOG.measure_stacks(EmbassyTime.now());
        Timer::after(STACKS_EVERY).await;
    }
}

#[embassy_executor::task]
async fn run_trial(
    node: Option<(Mesh, Kv, AppBeat<'static>)>,
    radio: RadioBefore,
    board: &'static BoardCell,
) {
    match trial::run(&ACCEPTANCE, node, radio, EmbassyTime).await {
        Verdict::Good => board.confirm_image(),
        Verdict::Undo => {
            board.refuse_image();
            Timer::after(REFUSE_LIMIT).await;
            panic!("the node does not restart");
        }
    }
}

// ---- The start ----

/// Whether the running image is on trial.
#[inline(never)]
fn find_trial(flash: &mut EspFlash<'static>, table: &Table) -> Option<Trial> {
    let found = Trial::find(flash, table.layout.ota_data.offset(), table.slot);
    // Without it, an image on trial would never be marked. So rather start again.
    found.unwrap_or_else(|error| panic!("the flash cannot be read: {error}"))
}

/// The partition table.
struct Table {
    layout: Layout,
    /// The one that is running: 0 or 1.
    slot: u32,
}

impl Table {
    #[inline(never)]
    fn read(flash: &mut Flash<'static, esp_hal::Blocking>) -> Self {
        let size = u32::try_from(flash.capacity()).unwrap_or(u32::MAX);
        let mut buffer = [0; PARTITION_TABLE_MAX_LEN];
        let table = match read_partition_table(flash, &mut buffer) {
            Ok(table) => table,
            Err(error) => panic!("the partition table cannot be read: {error:?}"),
        };
        let layout = match Layout::find(table.iter().map(TableEntry::from), size) {
            Ok(layout) => layout,
            Err(error) => panic!("{error}"),
        };
        let booted = match table.booted_partition() {
            Ok(Some(entry)) => (entry.raw_type(), entry.raw_subtype()),
            _ => panic!("the running image is in no partition"),
        };
        Self {
            layout,
            slot: u32::from(booted == Partition::Ota1.id()),
        }
    }
}

/// What [`launch`] needs besides the node.
struct Others {
    on_trial: bool,
    /// Without calibration data there is none, and the node can do everything else.
    battery: Option<Battery>,
    input: Input,
    output: Output,
    interrupt: FROM_CPU_INTR3<'static>,
}

/// Starts the node and all tasks.
///
/// Not a part of `main`, because the node is large, and each move would take that much stack once
/// more while it starts.
#[inline(never)]
fn launch(spawner: Spawner, setup: NodeSetup, others: Others) {
    let (port, radio, mesh) = match start(NODE.take(), setup) {
        Ok(Boot::Normal(node)) => {
            let board = node.board();
            let before = RadioBefore::of(node.report());
            if let Some(battery) = others.battery {
                spawner.spawn(or_panic(run_battery(battery, board)));
            }
            let beat = others.on_trial.then(|| node.add_beat()).flatten();
            let (applications, port, radio, mesh) = node.split();
            let saved = applications.kv("firmware");
            let (_sleep, [answering, watching]) = applications.split();
            spawner.spawn(or_panic(run_answers(answering)));
            match beat {
                Some(beat) => {
                    spawner.spawn(or_panic(run_trial(
                        Some((watching, saved, beat)),
                        before,
                        board,
                    )));
                }
                None => watching.can_sleep(None),
            }
            (port, radio, mesh)
        }
        Ok(Boot::Safe(node)) => {
            if others.on_trial {
                let before = RadioBefore::of(node.report());
                spawner.spawn(or_panic(run_trial(None, before, node.board())));
            }
            node.split()
        }
        Err(error) => panic!("{error:?}"),
    };

    // The radio can interrupt everything, and the mesh the applications and the console.
    static HIGH: StaticCell<InterruptExecutor<3>> = StaticCell::new();
    let high = HIGH.init(InterruptExecutor::new(others.interrupt));
    high.start(Priority::Priority3)
        .spawn(or_panic(run_radio(radio)));
    static STACK: ConstStaticCell<Stack<MESH_STACK>> = ConstStaticCell::new(Stack::new());
    static MIDDLE: StaticCell<Executor> = StaticCell::new();
    ThreadSpawner::from_static(LOG.watch_stack("mesh", STACK.take()))
        .with_name("mesh")
        .with_priority(1)
        .with_pinned_to(Cpu::ProCpu)
        .spawn(move || {
            let executor = MIDDLE.init(Executor::new());
            executor.run(|spawner| spawner.spawn(or_panic(run_mesh(mesh))))
        })
        .detach();
    let console = Console::new(port, others.input, others.output, EmbassyTime, &LOG);
    spawner.spawn(or_panic(run_console(console)));
    spawner.spawn(or_panic(run_stacks()));
}

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // Before anything that could hang, so that an update that does is undone.
    let platform = Esp32S3::new(p.RTC_TIMER, p.LPWR, |now, line| LOG.add(now, &line));
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0);
    // Before the large part of the start. The radio has no stack of its own: it interrupts the
    // others on theirs.
    LOG.watch_main_stack("main");

    let chip = ChipPeripherals {
        spi: p.SPI2,
        nss: p.GPIO8,
        sclk: p.GPIO9,
        mosi: p.GPIO10,
        miso: p.GPIO11,
        reset: p.GPIO12,
        busy: p.GPIO13,
        dio1: p.GPIO14,
    };
    #[cfg(feature = "v4")]
    let front_end = FrontEndPeripherals {
        supply: p.GPIO7,
        enable: p.GPIO2,
        kct8103l_mode: p.GPIO5,
        gc1109_mode: p.GPIO46,
        led: p.GPIO35,
    };
    #[cfg(feature = "v4-r8")]
    let front_end = FrontEndPeripherals {
        supply: p.GPIO7,
        enable: p.GPIO2,
        mode: p.GPIO5,
        led: p.GPIO46,
        vext: p.GPIO40,
    };
    let radio = or_panic(RadioParts::new(chip, front_end));

    let usb = usb_serial_jtag::Config::default();
    let usb = or_panic(UsbSerialJtag::new(p.USB_DEVICE, p.GPIO20, p.GPIO19, usb));
    let (input, output) = usb.into_async().split();

    // Lent, because without noise it does not come back.
    let mut adc = p.ADC1;
    let rng = rng::seed(p.RNG, adc.reborrow()).map(|(rng, _)| rng);

    let mut flash = or_panic(Flash::new(p.FLASH, flash::Config::default()));
    let table = Table::read(&mut flash);
    let mut flash = EspFlash::new(flash);
    let trial = find_trial(&mut flash, &table);
    let on_trial = trial.is_some();

    let battery = Battery::new(
        adc,
        p.GPIO1,
        #[cfg(feature = "v4")]
        p.GPIO37,
    );
    let setup = Setup {
        radio,
        calibrated: false,
        flash: NodeFlash::new(flash, trial, &ACCEPTANCE),
        stores: store_ranges(&table.layout),
        key_value: table.layout.key_value.range(),
        rng,
        time: EmbassyTime,
        platform,
        interface: &APPS,
        image_confirmed: !on_trial,
        config: CONFIG,
    };
    let others = Others {
        on_trial,
        battery: battery.ok(),
        input,
        output,
        interrupt: p.FROM_CPU_INTR3,
    };
    launch(spawner, setup, others);
}

/// Nothing that this is used for can fail for a reason that goes away.
fn or_panic<T, E: core::fmt::Debug>(result: Result<T, E>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{error:?}"),
    }
}
