#![allow(missing_docs)]

use core::time::Duration;
use std::sync::Arc;

use super::log_body::write_log_body;
use crate::{
    header::{VarHeader, VarKey, VarKeyKind, VarSeq},
    server::{WireRx, WireRxErrorKind, WireTx, WireTxErrorKind},
    standard_icd::LoggingTopic,
    Topic,
};

use bytes::Bytes;
use tokio::sync::{watch, Mutex};
use usb_gadget::function::custom::{EndpointReceiver, EndpointSender};

/// Default time in milliseconds to wait for the completion of sending
pub const DEFAULT_TIMEOUT_MS_PER_FRAME: usize = 2;
/// Default max packet size for USB Full Speed
pub const USB_FS_MAX_PACKET_SIZE: usize = 64;
/// Default max packet size for USB High Speed
pub const USB_HS_MAX_PACKET_SIZE: usize = 512;
/// Device interface GUID WinUSB registers for the interface.
pub const WINUSB_DEVICE_INTERFACE_GUID: uuid::Uuid =
    uuid::uuid!("9c6ea63d-bc8d-4a33-b6b8-a00da4ee2e3c");

/// A collection of types and aliases useful for importing the correct types
pub mod dispatch_impl {
    use std::io::{self, Error, ErrorKind};

    use usb_gadget::{
        function::{
            custom::{Endpoint, EndpointDirection, Event, Interface},
            Handle,
        },
        Class, Config, OsDescriptor, WebUsb,
    };

    /// Type alias for `WireTx` impl
    pub type WireTxImpl = super::UsbGadgetWireTx;
    /// Type alias for `WireRx` impl
    pub type WireRxImpl = super::UsbGadgetWireRx;
    /// Type alias for `WireSpawn` impl
    pub type WireSpawnImpl = crate::server::impls::tokio_shared::TokioWireSpawn;
    /// Type alias for the receive buffer
    pub type WireRxBuf = &'static mut [u8];

    pub use crate::server::impls::tokio_shared::tokio_spawn as spawn_fn;

    use usb_gadget::function::custom::{Association, Custom, OsExtCompat, OsExtProp};
    use usb_gadget::{Gadget, RegGadget};

    use crate::server::impls::usb_gadget::{UsbGadgetWireRx, UsbGadgetWireTx};

    /// A handy type for storing buffers and the RX/TX impls
    pub struct WireStorage {}

    impl WireStorage {
        pub const fn new() -> Self {
            Self {}
        }

        pub fn init(
            &'static self,
            gadget: Gadget,
            tx_buf: &'static mut [u8],
        ) -> Result<(RegGadget, WireTxImpl, WireRxImpl), io::Error> {
            let udc = usb_gadget::default_udc()?;

            let ((gadget, handle), wtx, wrx) = self.init_without_build(gadget, tx_buf);
            let reg = gadget
                .with_config(Config::new("config").with_function(handle))
                .bind(&udc)?;

            Ok((reg, wtx, wrx))
        }

        pub fn init_without_build(
            &'static self,
            gadget: Gadget,
            tx_buf: &'static mut [u8],
        ) -> ((Gadget, Handle), WireTxImpl, WireRxImpl) {
            let (ep_tx, ep_tx_dir) = EndpointDirection::device_to_host();
            let (ep_rx, ep_rx_dir) = EndpointDirection::host_to_device();

            let class = Class::vendor_specific(0x00, 0x00);
            let iname = "postcard-rpc";
            let (mut custom, handle) = Custom::builder()
                .with_interface(
                    Interface::new(class, iname)
                        .with_os_ext_compat(OsExtCompat::winusb())
                        .with_os_ext_prop(OsExtProp::device_interface_guid(
                            super::WINUSB_DEVICE_INTERFACE_GUID,
                        ))
                        // NOTE: IADs are currently broken on upstream usb-gadget - but we want this
                        //       https://github.com/surban/usb-gadget/issues/25
                        .with_association(&Association::new(class, iname))
                        .with_endpoint(Endpoint::bulk(ep_tx_dir))
                        .with_endpoint(Endpoint::bulk(ep_rx_dir)),
                )
                .build();

            let gadget = gadget
                .with_os_descriptor(OsDescriptor::microsoft())
                .with_web_usb(WebUsb::new(0xf1, "http://webusb.org"));

            let (enabled_tx, enabled_rx) = tokio::sync::watch::channel(false);

            // Listen to events on the custom function
            // The device will be unbound/removed when the `custom` interface is dropped
            tokio::spawn(async move {
                while let Ok(_) = custom.wait_event().await {
                    let event = custom.event()?;

                    match event {
                        Event::Enable => {
                            let _ = enabled_tx.send(true);
                        }
                        Event::Disable | Event::Suspend => {
                            let _ = enabled_tx.send(false);
                        }
                        _ => {}
                    }
                }

                Err::<(), io::Error>(Error::from(ErrorKind::BrokenPipe))
            });

            let wtx = UsbGadgetWireTx::new(ep_tx, enabled_rx.clone(), tx_buf);
            let wrx = UsbGadgetWireRx::new(ep_rx, enabled_rx.clone());

            ((gadget, handle), wtx, wrx)
        }
    }
}

//////////////////////////////////////////////////////////////////////////////
// RX
//////////////////////////////////////////////////////////////////////////////

/// The WireTX impl for usb-gadget
#[derive(Debug, Clone)]
pub struct UsbGadgetWireTx {
    inner: Arc<Mutex<UsbGadgetWireTxInner>>,
    ep_enabled: watch::Receiver<bool>,
}

impl UsbGadgetWireTx {
    pub fn new(
        ep_tx: EndpointSender,
        ep_enabled: watch::Receiver<bool>,
        tx_buf: &'static mut [u8],
    ) -> Self {
        let inner = UsbGadgetWireTxInner {
            ep_tx,
            log_seq: -1,
            tx_buf,
        };

        Self {
            inner: Arc::new(Mutex::new(inner)),
            ep_enabled,
        }
    }
}

#[derive(Debug)]
struct UsbGadgetWireTxInner {
    ep_tx: EndpointSender,
    log_seq: i16,
    tx_buf: &'static mut [u8],
}

impl WireTx for UsbGadgetWireTx {
    type Error = WireTxErrorKind;

    async fn wait_connection(&self) {
        let mut ep_enabled = self.ep_enabled.clone();
        let _ = ep_enabled.wait_for(|&enabled| enabled).await;
    }

    async fn send<T: serde::Serialize + ?Sized>(
        &self,
        hdr: crate::header::VarHeader,
        msg: &T,
    ) -> Result<(), Self::Error> {
        let bytes = {
            let mut inner = self.inner.lock().await;

            let (hdr_used, remain) = hdr
                .write_to_slice(&mut inner.tx_buf)
                .ok_or(WireTxErrorKind::Other)?;

            let bdy_used = postcard::to_slice(msg, remain).map_err(|_| WireTxErrorKind::Other)?;
            let used_total = hdr_used.len() + bdy_used.len();

            Bytes::copy_from_slice(&inner.tx_buf[0..used_total])
        };

        self.send_raw(&bytes).await
    }

    async fn send_raw(&self, buf: &[u8]) -> Result<(), Self::Error> {
        let mut inner = self.inner.lock().await;
        let UsbGadgetWireTxInner { ep_tx, .. } = &mut *inner;

        let packet_size = ep_tx
            .max_packet_size()
            .or(Err(WireTxErrorKind::ConnectionClosed))?;
        let num_packets = buf.len().div_ceil(packet_size);
        let timeout = Duration::from_millis((num_packets * DEFAULT_TIMEOUT_MS_PER_FRAME) as u64);

        let send = async {
            ep_tx
                .send_async(Bytes::copy_from_slice(buf))
                .await
                .or(Err(WireTxErrorKind::ConnectionClosed))?;

            Ok::<(), WireTxErrorKind>(())
        };

        let res = match tokio::time::timeout(timeout, send).await {
            Ok(res) => res,
            Err(_) => Err(WireTxErrorKind::Timeout),
        };

        // Timeout OR an underlying io::Error from send_async
        // EndpointSender::send_async might return errors of previously enqueued send operations,
        // so in any case it's better to try to clean up  to prevent future transfers from hanging
        if res.is_err() {
            let _ = ep_tx.cancel();
        }

        res
    }

    async fn send_log_str(
        &self,
        kkind: crate::header::VarKeyKind,
        s: &str,
    ) -> Result<(), Self::Error> {
        let bytes = {
            let mut inner = self.inner.lock().await;
            let UsbGadgetWireTxInner {
                log_seq, tx_buf, ..
            } = &mut *inner;

            let key = match kkind {
                VarKeyKind::Key1 => VarKey::Key1(LoggingTopic::TOPIC_KEY1),
                VarKeyKind::Key2 => VarKey::Key2(LoggingTopic::TOPIC_KEY2),
                VarKeyKind::Key4 => VarKey::Key4(LoggingTopic::TOPIC_KEY4),
                VarKeyKind::Key8 => VarKey::Key8(LoggingTopic::TOPIC_KEY),
            };
            let ctr = *log_seq;
            *log_seq = if ctr == i16::MIN { -1 } else { ctr - 1 };
            let wh = VarHeader {
                key,
                seq_no: VarSeq::Seq2(ctr),
            };

            let (hdr_used, remain) = wh.write_to_slice(tx_buf).ok_or(WireTxErrorKind::Other)?;
            let bdy_used = postcard::to_slice(s, remain).map_err(|_| WireTxErrorKind::Other)?;
            let used_total = hdr_used.len() + bdy_used.len();

            tx_buf
                .get(..used_total)
                .map(|used| Bytes::copy_from_slice(used))
        };

        match &bytes {
            Some(bytes) => self.send_raw(bytes).await,
            None => Err(WireTxErrorKind::Other),
        }
    }

    async fn send_log_fmt<'a>(
        &self,
        kkind: crate::header::VarKeyKind,
        args: core::fmt::Arguments<'a>,
    ) -> Result<(), Self::Error> {
        let bytes = {
            let mut inner = self.inner.lock().await;
            let UsbGadgetWireTxInner {
                log_seq, tx_buf, ..
            } = &mut *inner;

            let ttl_len = tx_buf.len();
            let key = match kkind {
                VarKeyKind::Key1 => VarKey::Key1(LoggingTopic::TOPIC_KEY1),
                VarKeyKind::Key2 => VarKey::Key2(LoggingTopic::TOPIC_KEY2),
                VarKeyKind::Key4 => VarKey::Key4(LoggingTopic::TOPIC_KEY4),
                VarKeyKind::Key8 => VarKey::Key8(LoggingTopic::TOPIC_KEY),
            };
            let ctr = *log_seq;
            *log_seq = if ctr == i16::MIN { -1 } else { ctr - 1 };
            let wh = VarHeader {
                key,
                seq_no: VarSeq::Seq2(ctr),
            };

            let Some((_hdr, remaining)) = wh.write_to_slice(tx_buf) else {
                return Err(WireTxErrorKind::Other);
            };
            let header_len = ttl_len - remaining.len();
            let Some(body_len) = write_log_body(remaining, args) else {
                return Err(WireTxErrorKind::Other);
            };

            // Calculate the TOTAL amount
            let act_used = header_len + body_len;

            tx_buf
                .get(..act_used)
                .map(|used| Bytes::copy_from_slice(used))
        };

        match &bytes {
            Some(bytes) => self.send_raw(bytes).await,
            None => Err(WireTxErrorKind::Other),
        }
    }
}

//////////////////////////////////////////////////////////////////////////////
// RX
//////////////////////////////////////////////////////////////////////////////

/// The WireRx impl for usb-gadget
#[derive(Debug, Clone)]
pub struct UsbGadgetWireRx {
    ep_rx: Arc<Mutex<EndpointReceiver>>,
    ep_enabled: watch::Receiver<bool>,
}

impl UsbGadgetWireRx {
    pub fn new(ep_rx: EndpointReceiver, ep_enabled: watch::Receiver<bool>) -> Self {
        Self {
            ep_rx: Arc::new(Mutex::new(ep_rx)),
            ep_enabled,
        }
    }
}

impl WireRx for UsbGadgetWireRx {
    type Error = WireRxErrorKind;

    async fn wait_connection(&mut self) {
        let _ = self.ep_enabled.wait_for(|&enabled| enabled).await;
    }

    async fn receive<'a>(&mut self, buf: &'a mut [u8]) -> Result<&'a mut [u8], Self::Error> {
        let mut ep_rx = self.ep_rx.lock().await;

        let data = ep_rx
            .recv_async(bytes::BytesMut::with_capacity(buf.len()))
            .await
            .or(Err(WireRxErrorKind::ConnectionClosed))?;

        match data {
            Some(data) => {
                if data.len() > buf.len() {
                    return Err(WireRxErrorKind::ReceivedMessageTooLarge);
                }

                buf[..data.len()].copy_from_slice(&data);
                Ok(&mut buf[..data.len()])
            }
            None => Ok(&mut buf[0..0]),
        }
    }
}
