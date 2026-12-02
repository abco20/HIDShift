use std::rc::Rc;

use hidshift::{
    HostId, HostPlatform, MANAGEMENT_EVENT_LEN, MANAGEMENT_EVENT_UUID,
    MANAGEMENT_HID_REQUEST_REPORT_ID, MANAGEMENT_HID_USAGE, MANAGEMENT_HID_USAGE_PAGE,
    MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_LEN, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementOutputTargetStatus, ManagementResponse,
    ManagementResponsePayload, ManagementStatus,
};
use hidshift_client::{HidManagementFrame, PendingRequest, decode_hid_input, encode_hid_request};
use hidshift_manager_ui::{LocalComputer, LocalComputerIdentity, LocalComputerMetadata};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Event, EventTarget};

type BytesCallback = Rc<dyn Fn(&[u8])>;
type DisconnectCallback = Rc<dyn Fn(String)>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NativeCompanionSnapshot {
    pub revision: u64,
    pub management_revision: u64,
    pub connection_revision: u64,
    pub status: Option<ManagementStatus>,
    pub output_status: Option<ManagementOutputTargetStatus>,
    pub host_names: [Option<String>; 4],
    pub connected: bool,
    pub connection_label: String,
    pub computer: LocalComputer,
    pub notifications_enabled: bool,
    pub notification_prompt_seen: bool,
    pub autostart_enabled: bool,
}

struct EventListener {
    target: EventTarget,
    name: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl EventListener {
    fn new(
        target: EventTarget,
        name: &'static str,
        handle: impl FnMut(Event) + 'static,
    ) -> Result<Self, String> {
        let callback = Closure::wrap(Box::new(handle) as Box<dyn FnMut(Event)>);
        target
            .add_event_listener_with_callback(name, callback.as_ref().unchecked_ref())
            .map_err(js_error)?;
        Ok(Self {
            target,
            name,
            callback,
        })
    }
}

impl Drop for EventListener {
    fn drop(&mut self) {
        let _ = self
            .target
            .remove_event_listener_with_callback(self.name, self.callback.as_ref().unchecked_ref());
    }
}

pub enum BrowserTransport {
    Tauri(TauriTransport),
    Bluetooth(BluetoothTransport),
    Hid(HidTransport),
}

impl BrowserTransport {
    pub async fn connect_bluetooth(
        on_bytes: BytesCallback,
        on_disconnect: DisconnectCallback,
        on_event: BytesCallback,
    ) -> Result<Rc<Self>, String> {
        if tauri_invoke().is_some() {
            return Ok(Rc::new(Self::Tauri(
                TauriTransport::connect(on_bytes).await?,
            )));
        }
        Ok(Rc::new(Self::Bluetooth(
            BluetoothTransport::connect(on_bytes, on_disconnect, on_event).await?,
        )))
    }

    pub async fn connect_hid(
        on_bytes: BytesCallback,
        on_disconnect: DisconnectCallback,
        on_event: BytesCallback,
    ) -> Result<Rc<Self>, String> {
        if tauri_invoke().is_some() {
            return Ok(Rc::new(Self::Tauri(
                TauriTransport::connect(on_bytes).await?,
            )));
        }
        Ok(Rc::new(Self::Hid(
            HidTransport::connect(on_bytes, on_disconnect, on_event).await?,
        )))
    }

    pub async fn write(&self, request: PendingRequest, fresh: bool) -> Result<(), String> {
        match self {
            Self::Tauri(transport) => transport.write(request, fresh).await,
            Self::Bluetooth(transport) => transport.write(request).await,
            Self::Hid(transport) => transport.write(request).await,
        }
    }

    pub fn is_bluetooth(&self) -> bool {
        matches!(self, Self::Bluetooth(_))
    }

    pub async fn read_bluetooth_response(&self, request_id: u8) -> Option<Vec<u8>> {
        let Self::Bluetooth(transport) = self else {
            return None;
        };
        let value = await_method(&transport.response_characteristic, "readValue", &[])
            .await
            .ok()?;
        bluetooth_value_bytes(&value)
            .filter(|response| response_matches_request(response, request_id))
    }

    pub fn label(&self) -> String {
        match self {
            Self::Tauri(transport) => transport.label.clone(),
            Self::Bluetooth(_) => "Bluetooth · HIDShift".into(),
            Self::Hid(_) => "有線 · HID".into(),
        }
    }
}

pub struct TauriTransport {
    on_bytes: BytesCallback,
    label: String,
    connection_revision: f64,
}

impl TauriTransport {
    async fn connect(on_bytes: BytesCallback) -> Result<Self, String> {
        let value = tauri_call("connect_hidshift", &Object::new()).await?;
        let label = Reflect::get(&value, &"label".into())
            .map_err(js_error)?
            .as_string()
            .ok_or("missing Companion transport label")?;
        let connection_revision = Reflect::get(&value, &"revision".into())
            .map_err(js_error)?
            .as_f64()
            .ok_or("missing Companion connection revision")?;
        Ok(Self {
            on_bytes,
            label,
            connection_revision,
        })
    }

    async fn write(&self, request: PendingRequest, fresh: bool) -> Result<(), String> {
        let args = Object::new();
        let request_bytes = Array::new();
        for byte in request.encode() {
            request_bytes.push(&JsValue::from_f64(f64::from(byte)));
        }
        Reflect::set(&args, &"request".into(), &request_bytes).map_err(js_error)?;
        Reflect::set(&args, &"fresh".into(), &JsValue::from_bool(fresh)).map_err(js_error)?;
        Reflect::set(
            &args,
            &"connectionRevision".into(),
            &JsValue::from_f64(self.connection_revision),
        )
        .map_err(js_error)?;
        let value = tauri_call("management_request", &args).await?;
        let bytes = Uint8Array::new(&value).to_vec();
        (self.on_bytes)(&bytes);
        Ok(())
    }
}

fn tauri_invoke() -> Option<Function> {
    let window: JsValue = web_sys::window()?.into();
    let internals = Reflect::get(&window, &"__TAURI_INTERNALS__".into()).ok()?;
    Reflect::get(&internals, &"invoke".into())
        .ok()?
        .dyn_into()
        .ok()
}

pub(crate) fn is_tauri() -> bool {
    tauri_invoke().is_some()
}

pub(crate) async fn native_snapshot() -> Result<NativeCompanionSnapshot, String> {
    let value = tauri_call("companion_snapshot", &Object::new()).await?;
    parse_native_snapshot(&value)
}

pub(crate) async fn set_native_notifications(
    enabled: bool,
) -> Result<NativeCompanionSnapshot, String> {
    let args = Object::new();
    Reflect::set(&args, &"enabled".into(), &JsValue::from_bool(enabled)).map_err(js_error)?;
    let value = tauri_call("set_notifications_enabled", &args).await?;
    parse_native_snapshot(&value)
}

pub(crate) async fn set_native_autostart(enabled: bool) -> Result<(), String> {
    let args = Object::new();
    Reflect::set(&args, &"enabled".into(), &JsValue::from_bool(enabled)).map_err(js_error)?;
    tauri_call("set_autostart", &args).await.map(|_| ())
}

pub(crate) async fn listen_native_snapshots(
    callback: Rc<dyn Fn(NativeCompanionSnapshot)>,
) -> Result<(), String> {
    let window: JsValue = web_sys::window().ok_or("window is unavailable")?.into();
    let internals = Reflect::get(&window, &"__TAURI_INTERNALS__".into()).map_err(js_error)?;
    let transform: Function = Reflect::get(&internals, &"transformCallback".into())
        .map_err(js_error)?
        .dyn_into()
        .map_err(|_| "Tauri transformCallback is unavailable")?;
    let closure = Closure::wrap(Box::new(move |event: JsValue| {
        let payload = Reflect::get(&event, &"payload".into()).unwrap_or(JsValue::UNDEFINED);
        if let Ok(snapshot) = parse_native_snapshot(&payload) {
            callback(snapshot);
        }
    }) as Box<dyn FnMut(JsValue)>);
    let handler = transform
        .call2(
            &JsValue::UNDEFINED,
            closure.as_ref().unchecked_ref(),
            &JsValue::FALSE,
        )
        .map_err(js_error)?;
    let args = Object::new();
    Reflect::set(&args, &"event".into(), &"hidshift://companion-state".into()).map_err(js_error)?;
    let target = Object::new();
    Reflect::set(&target, &"kind".into(), &"Any".into()).map_err(js_error)?;
    Reflect::set(&args, &"target".into(), &target).map_err(js_error)?;
    Reflect::set(&args, &"handler".into(), &handler).map_err(js_error)?;
    tauri_call("plugin:event|listen", &args).await?;
    // App owns the listener for the full WebView lifetime.
    closure.forget();
    Ok(())
}

fn parse_native_snapshot(value: &JsValue) -> Result<NativeCompanionSnapshot, String> {
    let string = |object: &JsValue, name: &str| {
        Reflect::get(object, &name.into())
            .map_err(js_error)?
            .as_string()
            .ok_or_else(|| format!("missing native snapshot field {name}"))
    };
    let boolean = |object: &JsValue, name: &str| {
        Reflect::get(object, &name.into())
            .map_err(js_error)?
            .as_bool()
            .ok_or_else(|| format!("missing native snapshot field {name}"))
    };
    let number = |object: &JsValue, name: &str| {
        Reflect::get(object, &name.into())
            .map_err(js_error)?
            .as_f64()
            .map(|number| number as u64)
            .ok_or_else(|| format!("missing native snapshot field {name}"))
    };
    let payload = |name| {
        let bytes = Reflect::get(value, &JsValue::from_str(name)).map_err(js_error)?;
        if bytes.is_null() || bytes.is_undefined() {
            return Ok(None);
        }
        ManagementResponse::decode(&Uint8Array::new(&bytes).to_vec())
            .map(|response| Some(response.payload))
            .map_err(|error| format!("invalid native {name}: {error:?}"))
    };
    let names = Array::from(&Reflect::get(value, &"host_names".into()).map_err(js_error)?);
    let kind = string(value, "connection_kind")?;
    let computer = Reflect::get(value, &"computer".into()).map_err(js_error)?;
    let platform = number(&computer, "platform")? as u8;
    let local_ble = Reflect::get(&computer, &"ble_host".into()).map_err(js_error)?;
    Ok(NativeCompanionSnapshot {
        revision: number(value, "revision")?,
        management_revision: number(value, "management_revision").unwrap_or_default(),
        connection_revision: number(value, "connection_revision")?,
        status: match payload("status")? {
            Some(ManagementResponsePayload::Status(status)) => Some(status),
            _ => None,
        },
        output_status: match payload("output_status")? {
            Some(ManagementResponsePayload::OutputTargetStatus(status)) => Some(status),
            _ => None,
        },
        host_names: std::array::from_fn(|index| names.get(index as u32).as_string()),
        connected: kind != "searching",
        connection_label: string(value, "connection_label")?,
        computer: LocalComputer {
            metadata: LocalComputerMetadata {
                name: string(&computer, "name")?,
                platform: HostPlatform::from_u8(platform)
                    .ok_or_else(|| format!("invalid native computer platform {platform}"))?,
            },
            identity: LocalComputerIdentity {
                ble_host: local_ble.as_f64().map(|value| HostId(value as u8)),
                wired: boolean(&computer, "wired")?,
            },
        },
        notifications_enabled: boolean(value, "notifications_enabled")?,
        notification_prompt_seen: boolean(value, "notification_prompt_seen")?,
        autostart_enabled: boolean(value, "autostart_enabled")?,
    })
}

async fn tauri_call(command: &str, args: &Object) -> Result<JsValue, String> {
    let invoke = tauri_invoke().ok_or("Tauri IPC is unavailable")?;
    let promise: Promise = invoke
        .call2(&JsValue::UNDEFINED, &command.into(), args)
        .map_err(js_error)?
        .dyn_into()
        .map_err(|_| "Tauri invoke did not return a Promise")?;
    JsFuture::from(promise).await.map_err(js_error)
}

struct BluetoothSession(JsValue);

impl Drop for BluetoothSession {
    fn drop(&mut self) {
        let _ = call_method(&self.0, "disconnect", &[]);
    }
}

pub struct BluetoothTransport {
    request_characteristic: JsValue,
    response_characteristic: JsValue,
    _notification: EventListener,
    _event_notification: Option<EventListener>,
    _disconnect: EventListener,
    _session: BluetoothSession,
}

impl BluetoothTransport {
    async fn connect(
        on_bytes: BytesCallback,
        on_disconnect: DisconnectCallback,
        on_event: BytesCallback,
    ) -> Result<Self, String> {
        let navigator = web_sys::window()
            .ok_or("window is unavailable")?
            .navigator();
        let bluetooth =
            Reflect::get(&navigator, &JsValue::from_str("bluetooth")).map_err(js_error)?;
        if bluetooth.is_undefined() {
            let window: JsValue = web_sys::window().ok_or("window is unavailable")?.into();
            let secure = Reflect::get(&window, &"isSecureContext".into())
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            return Err(if secure {
                "このブラウザでWeb Bluetooth APIを利用できません".into()
            } else {
                "Web BluetoothにはHTTPSまたはlocalhostが必要です。http://localhostで開いてください"
                    .into()
            });
        }

        let filter = Object::new();
        let services = Array::new();
        services.push(&JsValue::from_str(MANAGEMENT_SERVICE_UUID));
        Reflect::set(&filter, &"services".into(), &services).map_err(js_error)?;
        let filters = Array::new();
        filters.push(&filter);
        let options = Object::new();
        Reflect::set(&options, &"filters".into(), &filters).map_err(js_error)?;

        let device = await_method(&bluetooth, "requestDevice", &[options.into()]).await?;
        let session = BluetoothSession(Reflect::get(&device, &"gatt".into()).map_err(js_error)?);
        let server = await_method(&session.0, "connect", &[]).await?;
        let service = await_method(
            &server,
            "getPrimaryService",
            &[MANAGEMENT_SERVICE_UUID.into()],
        )
        .await?;
        let request_characteristic = await_method(
            &service,
            "getCharacteristic",
            &[MANAGEMENT_REQUEST_UUID.into()],
        )
        .await?;
        let response_characteristic = await_method(
            &service,
            "getCharacteristic",
            &[MANAGEMENT_RESPONSE_UUID.into()],
        )
        .await?;
        await_method(&response_characteristic, "startNotifications", &[]).await?;
        let response_target: EventTarget = response_characteristic
            .clone()
            .dyn_into()
            .map_err(|_| "Bluetooth response characteristic is not an EventTarget")?;
        let notification = EventListener::new(
            response_target,
            "characteristicvaluechanged",
            move |event| {
                // Let the pending request report malformed notifications immediately.
                on_bytes(&bluetooth_event_bytes(&event).unwrap_or_default());
            },
        )?;

        let event_notification = async {
            let characteristic = await_method(
                &service,
                "getCharacteristic",
                &[MANAGEMENT_EVENT_UUID.into()],
            )
            .await?;
            await_method(&characteristic, "startNotifications", &[]).await?;
            let target = characteristic
                .dyn_into::<EventTarget>()
                .map_err(|_| "Bluetooth event characteristic is not an EventTarget")?;
            EventListener::new(target, "characteristicvaluechanged", move |event| {
                if let Some(bytes) = bluetooth_event_bytes(&event)
                    && bytes.len() == MANAGEMENT_EVENT_LEN
                {
                    on_event(&bytes);
                }
            })
        }
        .await
        .ok();

        let device_target: EventTarget = device
            .dyn_into()
            .map_err(|_| "Bluetooth device is not an EventTarget")?;
        let disconnect = EventListener::new(device_target, "gattserverdisconnected", move |_| {
            on_disconnect("Bluetooth 接続が切れました".into());
        })?;

        if Reflect::get(&server, &"connected".into())
            .map_err(js_error)?
            .as_bool()
            == Some(false)
        {
            return Err("Bluetooth 接続が切れました".into());
        }
        Ok(Self {
            request_characteristic,
            response_characteristic,
            _notification: notification,
            _event_notification: event_notification,
            _disconnect: disconnect,
            _session: session,
        })
    }

    async fn write(&self, request: PendingRequest) -> Result<(), String> {
        let bytes = Uint8Array::from(request.encode().as_slice());
        await_method(
            &self.request_characteristic,
            "writeValueWithResponse",
            &[bytes.into()],
        )
        .await?;
        Ok(())
    }
}

struct OpenHidDevice(JsValue);

impl Drop for OpenHidDevice {
    fn drop(&mut self) {
        let device = self.0.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let _ = await_method(&device, "close", &[]).await;
        });
    }
}

pub struct HidTransport {
    _input_report: EventListener,
    _disconnect: EventListener,
    device: OpenHidDevice,
}

impl HidTransport {
    async fn connect(
        on_bytes: BytesCallback,
        on_disconnect: DisconnectCallback,
        on_event: BytesCallback,
    ) -> Result<Self, String> {
        let navigator = web_sys::window()
            .ok_or("window is unavailable")?
            .navigator();
        let hid = Reflect::get(&navigator, &"hid".into()).map_err(js_error)?;
        if hid.is_undefined() {
            return Err("このブラウザはWebHIDに対応していません".into());
        }
        let filter = Object::new();
        Reflect::set(
            &filter,
            &"vendorId".into(),
            &JsValue::from_f64(f64::from(hidshift::fallback::FALLBACK_USB_VENDOR_ID)),
        )
        .map_err(js_error)?;
        Reflect::set(
            &filter,
            &"productId".into(),
            &JsValue::from_f64(f64::from(hidshift::fallback::FALLBACK_USB_PRODUCT_ID)),
        )
        .map_err(js_error)?;
        Reflect::set(
            &filter,
            &"usagePage".into(),
            &JsValue::from_f64(f64::from(MANAGEMENT_HID_USAGE_PAGE)),
        )
        .map_err(js_error)?;
        Reflect::set(
            &filter,
            &"usage".into(),
            &JsValue::from_f64(f64::from(MANAGEMENT_HID_USAGE)),
        )
        .map_err(js_error)?;
        let filters = Array::new();
        filters.push(&filter);
        let options = Object::new();
        Reflect::set(&options, &"filters".into(), &filters).map_err(js_error)?;
        let devices = Array::from(&await_method(&hid, "requestDevice", &[options.into()]).await?);
        let device = devices.get(0);
        if device.is_undefined() {
            return Err("HIDShiftが選択されませんでした".into());
        }
        await_method(&device, "open", &[]).await?;
        let device = OpenHidDevice(device);

        let device_target: EventTarget = device
            .0
            .clone()
            .dyn_into()
            .map_err(|_| "HID device is not an EventTarget")?;
        let input_report =
            EventListener::new(
                device_target,
                "inputreport",
                move |event| match hid_event_frame(&event) {
                    Some(HidManagementFrame::Response(response)) => on_bytes(&response),
                    Some(HidManagementFrame::Event(event)) => on_event(&event),
                    None => {}
                },
            )?;

        let hid_target: EventTarget = hid
            .dyn_into()
            .map_err(|_| "WebHID manager is not an EventTarget")?;
        let disconnected_device = device.0.clone();
        let disconnect = EventListener::new(hid_target, "disconnect", move |event| {
            let event_device = Reflect::get(&event, &"device".into()).unwrap_or_default();
            if Object::is(&event_device, &disconnected_device) {
                on_disconnect("USB HID接続が切れました".into());
            }
        })?;

        Ok(Self {
            device,
            _input_report: input_report,
            _disconnect: disconnect,
        })
    }

    async fn write(&self, request: PendingRequest) -> Result<(), String> {
        let packet = encode_hid_request(request);
        let bytes = Uint8Array::from(&packet[1..]);
        await_method(
            &self.device.0,
            "sendReport",
            &[
                JsValue::from_f64(f64::from(MANAGEMENT_HID_REQUEST_REPORT_ID)),
                bytes.into(),
            ],
        )
        .await?;
        Ok(())
    }
}

fn hid_event_frame(event: &Event) -> Option<HidManagementFrame> {
    let report_id = Reflect::get(event, &"reportId".into()).ok()?.as_f64()? as u8;
    let value = Reflect::get(event, &"data".into()).ok()?;
    let bytes = data_view_bytes(&value)?;
    decode_hid_input(report_id, &bytes)
}

fn bluetooth_event_bytes(event: &Event) -> Option<Vec<u8>> {
    let target = event.target().or_else(|| event.current_target())?;
    let value = Reflect::get(&target, &"value".into()).ok()?;
    data_view_bytes(&value)
}

fn bluetooth_value_bytes(value: &JsValue) -> Option<Vec<u8>> {
    let bytes = data_view_bytes(value)?;
    (bytes.len() == MANAGEMENT_RESPONSE_LEN).then_some(bytes)
}

fn data_view_bytes(value: &JsValue) -> Option<Vec<u8>> {
    let buffer = Reflect::get(value, &"buffer".into()).ok()?;
    let offset = Reflect::get(value, &"byteOffset".into()).ok()?.as_f64()? as u32;
    let length = Reflect::get(value, &"byteLength".into()).ok()?.as_f64()? as u32;
    Some(Uint8Array::new_with_byte_offset_and_length(&buffer, offset, length).to_vec())
}

fn response_matches_request(response: &[u8], request_id: u8) -> bool {
    response.len() == MANAGEMENT_RESPONSE_LEN
        && response.get(1) == Some(&request_id)
        && response.iter().any(|byte| *byte != 0)
}

async fn await_method(target: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let value = call_method(target, name, args)?;
    let promise: Promise = value
        .dyn_into()
        .map_err(|_| format!("{name} did not return a Promise"))?;
    JsFuture::from(promise).await.map_err(js_error)
}

fn call_method(target: &JsValue, name: &str, args: &[JsValue]) -> Result<JsValue, String> {
    let function: Function = Reflect::get(target, &JsValue::from_str(name))
        .map_err(js_error)?
        .dyn_into()
        .map_err(|_| format!("browser method {name} is unavailable"))?;
    let arguments = Array::new();
    for argument in args {
        arguments.push(argument);
    }
    function.apply(target, &arguments).map_err(js_error)
}

fn js_error(error: JsValue) -> String {
    error
        .as_string()
        .or_else(|| Reflect::get(&error, &"message".into()).ok()?.as_string())
        .unwrap_or_else(|| format!("{error:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_fallback_accepts_only_the_current_response() {
        assert!(!response_matches_request(&[0; MANAGEMENT_RESPONSE_LEN], 0));
        let mut response = [0; MANAGEMENT_RESPONSE_LEN];
        response[0] = hidshift::MANAGEMENT_PROTOCOL_VERSION;
        assert!(response_matches_request(&response, 0));
        response[1] = 7;

        assert!(response_matches_request(&response, 7));
        assert!(!response_matches_request(&response, 6));
        assert!(!response_matches_request(
            &response[..MANAGEMENT_RESPONSE_LEN - 1],
            7
        ));
    }
}
