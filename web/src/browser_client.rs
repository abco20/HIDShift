use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures_channel::oneshot;
use futures_util::future::{Either, select};
use futures_util::lock::Mutex;
use gloo_timers::future::TimeoutFuture;
use hidshift::management::{ManagementCommand, ManagementResponse};
use hidshift_client::{ManagementClient, PendingRequest};

use crate::transport::BrowserTransport;

const REQUEST_TIMEOUT_MS: u32 = 10_000;
const BLE_RESPONSE_FALLBACK_MS: u32 = 250;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrowserClientError {
    Busy,
    Disconnected,
    Transport(String),
    Protocol(String),
    Rejected(hidshift::management::ManagementResult),
    Timeout,
}

pub struct BrowserClient {
    connection_id: Cell<u64>,
    requests: Mutex<()>,
    protocol: RefCell<ManagementClient>,
    transport: RefCell<Option<Rc<BrowserTransport>>>,
    disconnect_sender: RefCell<Option<oneshot::Sender<()>>>,
    response_sender:
        RefCell<Option<oneshot::Sender<Result<ManagementResponse, BrowserClientError>>>>,
}

impl BrowserClient {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            connection_id: Cell::new(0),
            requests: Mutex::new(()),
            protocol: RefCell::new(ManagementClient::new(0)),
            transport: RefCell::new(None),
            disconnect_sender: RefCell::new(None),
            response_sender: RefCell::new(None),
        })
    }

    pub fn attach(self: &Rc<Self>, transport: Rc<BrowserTransport>) {
        *self.transport.borrow_mut() = Some(transport);
    }

    pub fn connection_id(&self) -> u64 {
        self.connection_id.get()
    }

    pub fn detach(&self) {
        self.connection_id
            .set(self.connection_id.get().wrapping_add(1));
        self.protocol.borrow_mut().cancel();
        if let Some(sender) = self.disconnect_sender.borrow_mut().take() {
            let _ = sender.send(());
        }
        self.response_sender.borrow_mut().take();
        self.transport.borrow_mut().take();
    }

    pub fn receive(&self, bytes: &[u8]) {
        let accepted = self.protocol.borrow_mut().accept_notification(bytes);
        let response = match accepted {
            Ok(Some(response)) => Ok(response),
            Ok(None) => return,
            Err(error) => {
                if !self.protocol.borrow().is_pending() {
                    return;
                }
                self.protocol.borrow_mut().cancel();
                Err(BrowserClientError::Protocol(format!(
                    "firmware response rejected: {error:?}; bytes={bytes:02x?}"
                )))
            }
        };
        if let Some(sender) = self.response_sender.borrow_mut().take() {
            let _ = sender.send(response);
        }
    }

    pub async fn request(
        &self,
        connection_id: u64,
        command: ManagementCommand,
        fresh: bool,
    ) -> Result<ManagementResponse, BrowserClientError> {
        self.request_if(connection_id, command, fresh, || true)
            .await?
            .ok_or(BrowserClientError::Disconnected)
    }

    pub async fn request_if(
        &self,
        connection_id: u64,
        command: ManagementCommand,
        fresh: bool,
        needed: impl FnOnce() -> bool,
    ) -> Result<Option<ManagementResponse>, BrowserClientError> {
        let _request = self.requests.lock().await;
        if self.connection_id() != connection_id {
            return Err(BrowserClientError::Disconnected);
        }
        if !needed() {
            return Ok(None);
        }
        let result = self
            .request_with_timeout(command, fresh, REQUEST_TIMEOUT_MS)
            .await;
        if self.connection_id() != connection_id {
            return Err(BrowserClientError::Disconnected);
        }
        result.map(Some)
    }

    async fn request_with_timeout(
        &self,
        command: ManagementCommand,
        fresh: bool,
        timeout_ms: u32,
    ) -> Result<ManagementResponse, BrowserClientError> {
        let (mut exchange, request) = self.begin_exchange(command)?;
        let transport = self
            .transport
            .borrow()
            .clone()
            .ok_or(BrowserClientError::Disconnected)?;
        // The Companion IPC write only returns after the response, so the
        // timeout has to cover the write as well as the notification wait.
        let response = async {
            transport
                .write(request, fresh)
                .await
                .map_err(BrowserClientError::Transport)?;
            let receiver = &mut exchange.receiver;
            let result = if transport.is_bluetooth() {
                let fallback = async {
                    loop {
                        TimeoutFuture::new(BLE_RESPONSE_FALLBACK_MS).await;
                        if let Some(bytes) = transport.read_bluetooth_response().await
                            && self.protocol.borrow().has_readback(&bytes)
                        {
                            self.receive(&bytes);
                            break;
                        }
                    }
                };
                match select(receiver, Box::pin(fallback)).await {
                    Either::Left((result, _)) => result,
                    Either::Right(((), receiver)) => receiver.await,
                }
            } else {
                receiver.await
            };
            result.map_err(|_| BrowserClientError::Disconnected)?
        };
        let deadline = async {
            match select(&mut exchange.disconnected, TimeoutFuture::new(timeout_ms)).await {
                Either::Left(_) => BrowserClientError::Disconnected,
                Either::Right(_) => BrowserClientError::Timeout,
            }
        };
        match select(Box::pin(deadline), Box::pin(response)).await {
            Either::Left((error, _)) => Err(error),
            Either::Right((result, _)) => result,
        }
    }

    fn begin_exchange(
        &self,
        command: ManagementCommand,
    ) -> Result<(PendingExchange<'_>, PendingRequest), BrowserClientError> {
        if self.response_sender.borrow().is_some() {
            return Err(BrowserClientError::Busy);
        }
        let request = self
            .protocol
            .borrow_mut()
            .begin(command)
            .map_err(|error| BrowserClientError::Protocol(format!("{error:?}")))?;
        let (sender, receiver) = oneshot::channel();
        *self.response_sender.borrow_mut() = Some(sender);
        let (sender, disconnected) = oneshot::channel();
        *self.disconnect_sender.borrow_mut() = Some(sender);
        Ok((
            PendingExchange {
                client: self,
                receiver,
                disconnected,
            },
            request,
        ))
    }
}

/// The single in-flight request slot.
///
/// Dropping it after an error, a timeout, or cancellation of the caller's
/// future releases the slot, so later requests are not rejected as `Busy`.
struct PendingExchange<'a> {
    client: &'a BrowserClient,
    receiver: oneshot::Receiver<Result<ManagementResponse, BrowserClientError>>,
    disconnected: oneshot::Receiver<()>,
}

impl Drop for PendingExchange<'_> {
    fn drop(&mut self) {
        self.client.disconnect_sender.borrow_mut().take();
        // `receive` and `detach` take the sender once the exchange is settled.
        if self.client.response_sender.borrow_mut().take().is_some() {
            self.client.protocol.borrow_mut().cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use hidshift::management::{
        MANAGEMENT_RESPONSE_LEN, ManagementCommand, ManagementResponsePayload, ManagementResult,
        ManagementStatus,
    };

    use super::*;

    #[test]
    fn queued_reads_are_cancelled_when_the_target_is_hidden_or_the_connection_changes() {
        let client = BrowserClient::new();
        let connection = client.connection_id();
        let guard = client.requests.try_lock().unwrap();
        let mut request =
            Box::pin(client.request_if(connection, ManagementCommand::GetStatus, false, || false));
        assert!((&mut request).now_or_never().is_none());
        drop(guard);
        assert_eq!(request.now_or_never(), Some(Ok(None)));

        let guard = client.requests.try_lock().unwrap();
        let mut request = Box::pin(client.request(connection, ManagementCommand::GetStatus, false));
        assert!((&mut request).now_or_never().is_none());
        client.detach();
        drop(guard);
        assert_eq!(
            request.now_or_never(),
            Some(Err(BrowserClientError::Disconnected))
        );
    }

    #[test]
    fn detaching_cancels_an_exchange_even_after_its_response_arrives() {
        let client = BrowserClient::new();
        let (mut exchange, request) = client.begin_exchange(ManagementCommand::GetStatus).unwrap();
        client.receive(&response(request.request().request_id));
        assert!((&mut exchange.disconnected).now_or_never().is_none());

        client.detach();

        assert_eq!((&mut exchange.disconnected).now_or_never(), Some(Ok(())));
        drop(exchange);
        assert!(client.begin_exchange(ManagementCommand::GetStatus).is_ok());
    }

    #[test]
    fn abandoned_request_releases_the_slot_for_the_next_request() {
        // A Companion request whose IPC never returns used to keep the slot
        // forever, so every later request failed as Busy.
        let client = BrowserClient::new();
        let (exchange, _request) = client.begin_exchange(ManagementCommand::GetStatus).unwrap();
        assert!(matches!(
            client.begin_exchange(ManagementCommand::GetStatus),
            Err(BrowserClientError::Busy)
        ));

        drop(exchange);

        assert!(!client.protocol.borrow().is_pending());
        assert!(client.begin_exchange(ManagementCommand::GetStatus).is_ok());
    }

    #[test]
    fn completed_request_releases_the_slot() {
        let client = BrowserClient::new();
        let (mut exchange, request) = client.begin_exchange(ManagementCommand::GetStatus).unwrap();
        client.receive(&response(request.request().request_id));
        assert!(matches!(
            (&mut exchange.receiver).now_or_never(),
            Some(Ok(Ok(_)))
        ));

        drop(exchange);

        assert!(client.begin_exchange(ManagementCommand::GetStatus).is_ok());
    }

    fn response(request_id: u8) -> [u8; MANAGEMENT_RESPONSE_LEN] {
        ManagementResponse {
            request_id,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
        }
        .encode()
    }

    #[test]
    fn stale_notification_does_not_fail_the_pending_request() {
        let client = BrowserClient::new();
        client
            .protocol
            .borrow_mut()
            .begin(ManagementCommand::GetStatus)
            .unwrap();
        let (sender, receiver) = oneshot::channel();
        *client.response_sender.borrow_mut() = Some(sender);

        client.receive(&response(255));

        assert!(client.protocol.borrow().is_pending());
        assert!(client.response_sender.borrow().is_some());

        client.receive(&response(0));

        assert!(matches!(
            receiver.now_or_never(),
            Some(Ok(Ok(ManagementResponse { request_id: 0, .. })))
        ));
        assert!(!client.protocol.borrow().is_pending());
    }

    #[test]
    fn malformed_response_fails_pending_request_instead_of_timing_out() {
        let client = BrowserClient::new();
        client
            .protocol
            .borrow_mut()
            .begin(ManagementCommand::GetStatus)
            .unwrap();
        let (sender, receiver) = oneshot::channel();
        *client.response_sender.borrow_mut() = Some(sender);

        let mut malformed_current = [0xff; 20];
        malformed_current[1] = 0;
        client.receive(&malformed_current);

        assert!(matches!(
            receiver.now_or_never(),
            Some(Ok(Err(BrowserClientError::Protocol(message))))
                if message.contains("firmware response rejected")
                    && message.contains("bytes=")
        ));
        assert!(!client.protocol.borrow().is_pending());
    }

    #[test]
    fn unsolicited_invalid_notification_is_ignored() {
        let client = BrowserClient::new();

        client.receive(&[0xff; 20]);

        assert!(client.response_sender.borrow().is_none());
        assert!(!client.protocol.borrow().is_pending());
    }
}
