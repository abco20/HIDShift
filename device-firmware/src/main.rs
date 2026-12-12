#![no_std]
#![no_main]

mod boot_presentation;
mod profile_store;
mod uart_link;
mod usb_dynamic;
mod usb_service;
mod usb_signaling;

use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO48, RMT};
use esp_hal::rmt::{CHANNEL_RAM_SIZE, PulseCode, Rmt, TxChannelConfig, TxChannelCreator};
use esp_hal::time::Rate;
use esp_hal::uart::{Config as UartConfig, Uart};
use hidshift::fallback::build_fallback_mirror_image;
use hidshift::interchip::{LINK_BAUD, ProfileTransferReceiver};
use hidshift::mirror::{HSMI_MAX_SIZE, UsbDevicePlan, validate_mirror_image};
use static_cell::StaticCell;
use uart_link::UartLink;
use usb_device::bus::UsbBus;
use usb_dynamic::DynamicUsb;
use usb_service::{UsbService, build_dynamic_device};

esp_bootloader_esp_idf::esp_app_desc!();

static USB_ENDPOINT_MEMORY: StaticCell<[u32; 1024]> = StaticCell::new();
static PROFILE_STAGING: StaticCell<[u8; HSMI_MAX_SIZE]> = StaticCell::new();
static PROFILE_ACTIVE_IMAGE: StaticCell<[u8; HSMI_MAX_SIZE]> = StaticCell::new();
static FALLBACK_IMAGE: StaticCell<[u8; 1024]> = StaticCell::new();

#[esp_hal::main]
fn main() -> ! {
    esp_println::logger::init_logger_from_env();
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    if let Err(stage) = turn_off_onboard_led(peripherals.RMT, peripherals.GPIO48) {
        log::warn!("onboard LED: {stage} failed");
    }
    let session_id = nonzero_session(esp_hal::rng::Rng::new().random());
    let mut profile_store = match profile_store::open(peripherals.FLASH) {
        Ok(store) => Some(store),
        Err(error) => {
            log::error!("device-profile: storage unavailable {:?}", error);
            None
        }
    };
    let (presentation_profile_hash, dynamic_plan, fallback) =
        match load_boot_profile(&mut profile_store) {
            Some((profile_hash, plan)) => (profile_hash, plan, false),
            None => (0, load_fallback_profile(), true),
        };
    let profile_receiver = ProfileTransferReceiver::new(PROFILE_STAGING.init([0; HSMI_MAX_SIZE]));

    let usb = esp_hal::otg_fs::Usb::new(peripherals.USB0, peripherals.GPIO20, peripherals.GPIO19);
    #[cfg(feature = "hardware-e2e")]
    usb_signaling::run_hardware_self_test();
    let endpoint_memory = USB_ENDPOINT_MEMORY.init([0; 1024]);
    let usb_bus = esp_hal::otg_fs::UsbBus::new(usb, endpoint_memory);
    let uart = match Uart::new(
        peripherals.UART1,
        UartConfig::default().with_baudrate(LINK_BAUD),
    ) {
        Ok(uart) => uart.with_rx(peripherals.GPIO11).with_tx(peripherals.GPIO9),
        Err(error) => fatal("UART1", error),
    };

    let dynamic = match DynamicUsb::new(&usb_bus, dynamic_plan, fallback) {
        Ok(dynamic) => dynamic,
        Err(error) => fatal("dynamic endpoints", error),
    };
    let usb_device = build_dynamic_device(&usb_bus, &dynamic);

    let mut usb = UsbService::new(usb_device, dynamic, presentation_profile_hash);
    let mut link = UartLink::new(
        uart,
        session_id,
        usb.state(),
        profile_store,
        profile_receiver,
    );
    run(&mut link, &mut usb, peripherals.USB_DEVICE)
}

#[inline(never)]
fn run<B: UsbBus>(
    link: &mut UartLink,
    usb: &mut UsbService<'_, B>,
    usb_jtag: esp_hal::peripherals::USB_DEVICE<'static>,
) -> ! {
    loop {
        link.receive(usb);
        // Give input the next IN slot and collect XFRC before selecting a reply.
        // An echo can carry this frame's ACK.
        usb.service(&mut link.protocol);
        if let Some(mode) = link.transmit() {
            usb_signaling::enter_update_mode(mode, usb_jtag);
        }
    }
}

fn turn_off_onboard_led(rmt: RMT<'_>, pin: GPIO48<'_>) -> Result<(), &'static str> {
    // At 20 MHz, a zero bit is 350 ns high and 900 ns low. The 300 us low
    // intervals reset the WS2812 receiver before the frame and latch black after it.
    const ZERO_BIT: PulseCode = PulseCode::new(Level::High, 7, Level::Low, 18);
    const RESET: PulseCode = PulseCode::new(Level::Low, 3_000, Level::Low, 3_000);
    static OFF_FRAME: [PulseCode; 27] = {
        let mut frame = [ZERO_BIT; 27];
        frame[0] = RESET;
        frame[25] = RESET;
        frame[26] = PulseCode::end_marker();
        assert!(frame.len() <= CHANNEL_RAM_SIZE);
        frame
    };

    // The GPIO output latch stays low when the RMT channel disconnects.
    // This also keeps the active-high indicator off on boards that share GPIO48.
    let pin = Output::new(pin, Level::Low, OutputConfig::default());
    let rmt = Rmt::new(rmt, Rate::from_mhz(20)).map_err(|_| "RMT initialization")?;
    let config = TxChannelConfig::default()
        .with_clk_divider(1)
        .with_idle_output(true);
    let channel = rmt
        .channel0
        .configure_tx(&config)
        .map_err(|_| "RMT channel configuration")?
        .with_pin(pin);
    channel
        .transmit(&OFF_FRAME)
        .map_err(|_| "black frame start")?
        .wait()
        .map_err(|_| "black frame transmission")?;
    Ok(())
}

fn load_fallback_profile() -> UsbDevicePlan<'static> {
    let image = FALLBACK_IMAGE.init([0; 1024]);
    let length = match build_fallback_mirror_image(image) {
        Ok(length) => length,
        Err(error) => fatal("fallback image", error),
    };
    match validate_mirror_image(&image[..length]) {
        Ok(plan) => plan,
        Err(error) => fatal("fallback plan", error),
    }
}

fn load_boot_profile(
    store: &mut Option<profile_store::DeviceProfileStore>,
) -> Option<(u32, UsbDevicePlan<'static>)> {
    let Some(profile_hash) = boot_presentation::take_mirror_profile() else {
        log::info!("device-presentation: fallback boot");
        return None;
    };
    log::info!("device-presentation: requested mirror {:08x}", profile_hash);
    let Some(store) = store.as_mut() else {
        log::error!("device-presentation: mirror storage unavailable");
        return None;
    };
    let Some(profile) = store.find(profile_hash).ok().flatten() else {
        log::error!(
            "device-presentation: profile {:08x} not found",
            profile_hash
        );
        return None;
    };
    let image = PROFILE_ACTIVE_IMAGE.init([0; HSMI_MAX_SIZE]);
    if let Err(error) = store.read_profile(profile, image) {
        log::error!("device-presentation: profile read failed {:?}", error);
        return None;
    }
    let image: &'static [u8] = &image[..profile.length];
    let plan = match validate_mirror_image(image) {
        Ok(plan) => plan,
        Err(error) => {
            log::error!("device-presentation: stored profile invalid {:?}", error);
            return None;
        }
    };
    log::info!("device-presentation: mirror {:08x} ready", profile_hash);
    Some((profile_hash, plan))
}

fn now_ms() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_millis()
}

fn fatal<T: core::fmt::Debug>(context: &str, error: T) -> ! {
    log::error!("device: {} setup failed {:?}", context, error);
    esp_hal::system::software_reset()
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}
