use crate::app::{BluetoothRouteIcon, UsbRouteIcon, text};
use crate::state::{AppState, Page};
use leptos::prelude::*;

pub(crate) fn setup_page(state: AppState, page: Page) -> impl IntoView {
    let locale = state.locale.get();
    let native = crate::transport::is_tauri();
    let ble = state.clone();
    let usb = state.clone();
    let description = match page {
        Page::Destinations => text(
            locale,
            "本体に接続すると、PCやタブレットを登録・管理できます。",
            "Connect to register and manage computers and tablets.",
        ),
        Page::Inputs => text(
            locale,
            "本体に接続すると、USB機器の認識状態を確認できます。",
            "Connect to check which USB devices are recognized.",
        ),
        Page::Customize => text(
            locale,
            "本体に接続すると、キーの割り当てやマウス感度を変更できます。",
            "Connect to edit key mappings and mouse sensitivity.",
        ),
        _ => text(
            locale,
            "キーボードやマウスの送信先を切り替え、操作をカスタマイズできます。",
            "Switch where your keyboard and mouse send input and customize their controls.",
        ),
    };
    view! {
        <div class="page-header"><h1>{page.title(locale)}</h1></div>
        <section class="connect-panel">
            <h2>{if native {text(locale,"HIDShiftを検索中","Searching for HIDShift")} else {text(locale,"HIDShiftへ接続","Connect to HIDShift")}}</h2>
            <p>{description}</p>
            {state.last_output.get().map(|name| view! { <p>{text(locale,"切断前の送信先","Last destination")}" · "{name}</p> })}
            {if native {
                view! {<p role="status">{text(locale,"本体の電源を入れてください。USBまたはBluetoothで自動的に接続します。","Power on your device. Companion will connect over USB or Bluetooth automatically.")}</p>}.into_any()
            } else {
                view! {
                    <div class="connect-actions">
                        <button disabled=move || state.busy.get() on:click=move |_| ble.connect(true)><BluetoothRouteIcon/>{text(locale,"Bluetoothで接続","Connect with Bluetooth")}</button>
                        <button class="secondary" disabled=move || state.busy.get() on:click=move |_| usb.connect(false)><UsbRouteIcon/>{text(locale,"USB HIDで接続","Connect with USB HID")}</button>
                    </div>
                }.into_any()
            }}
        </section>
        <section class="setup-steps">
            <h2>{text(locale,"初めて使うとき","Getting started")}</h2>
            <ol>
                <li><strong>{text(locale,"本体を接続","Connect the bridge")}</strong>
                    <p>{if native {text(locale,"本体に電源を入れ、自動検出を待ちます。","Power on HIDShift and wait for discovery.")} else {text(locale,"接続方法を選び、機器一覧でHIDShiftを選択します。","Choose a connection above, then select HIDShift in the device list.")}}</p></li>
                <li><strong>{text(locale,"入力機器をつなぐ","Plug in your devices")}</strong>
                    <p>{text(locale,"キーボードやマウスを本体のUSB端子につなぎます。","Plug a keyboard or mouse into the bridge’s USB host port.")}</p></li>
                <li><strong>{text(locale,"送信先を選ぶ","Choose a destination")}</strong>
                    <p>{text(locale,"「接続先」でPCやタブレットを追加し、ホームで切り替えます。","Add a computer or tablet in Destinations, then switch from Home.")}</p></li>
            </ol>
        </section>
        <details class="help">
            <summary>{text(locale,"接続できないとき","Trouble connecting?")}</summary>
            <p>{text(locale,"Bluetoothをオンにして、本体を近くに置いてください。初回のペアリングは標準設定で本体ボタンを3秒以上8秒未満押して離します。","Enable Bluetooth and move HIDShift closer. With default settings, hold the device button for 3 to under 8 seconds, then release to pair.")}</p>
            <p>{text(locale,"USB HID接続にはDevice S3とデータ通信対応のUSBケーブルが必要です。","USB HID requires a Device S3 and a data-capable USB cable.")}</p>
            {(!native).then(||view!{<p>{text(locale,"Web BluetoothまたはWebHIDに対応したブラウザで開いてください。","Use a browser that supports Web Bluetooth or WebHID.")}</p>})}
        </details>
    }
}
