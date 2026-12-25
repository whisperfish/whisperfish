// XXX maybe the session-to-db migration should move into the store module.
pub mod migrations;

mod attachment;
#[cfg(feature = "calling")]
mod call;
mod dme;
mod early_receipt_cache;
mod groupv2;
mod linked_devices;
mod message_expiry;
mod profile_upload;
pub mod resize_image;
mod retofu;
mod service_error_ext;
mod unidentified;
#[cfg(feature = "voice-note-transcription")]
mod voice_note_transcription;
use service_error_ext::*;

use self::early_receipt_cache::EarlyReceiptCache;
pub use self::groupv2::*;
pub use self::linked_devices::*;
use self::migrations::MigrationCondVar;
pub use self::profile_upload::*;
use self::unidentified::UnidentifiedCertificates;
use anyhow::anyhow;
use attachment::FetchAttachment;
use image::GenericImageView;
use itertools::Itertools;
use libsignal_service::ServiceIdExt;
use libsignal_service::cipher::SealedSenderDecryptionError;
use libsignal_service::groups_v2::Role;
use libsignal_service::libsignal_account_keys::AccountEntropyPool;
use libsignal_service::messagepipe::Incoming;
use libsignal_service::proto::NullMessage;
use libsignal_service::proto::SyncMessage;
use libsignal_service::proto::data_message::{Delete, Quote};
use libsignal_service::proto::sync_message::Blocked;
use libsignal_service::proto::sync_message::Configuration;
use libsignal_service::proto::sync_message::Content as SyncMessageContent;
use libsignal_service::proto::sync_message::Keys;
use libsignal_service::proto::sync_message::MessageRequestResponse;
use libsignal_service::proto::sync_message::Read;
use libsignal_service::proto::sync_message::Sent;
use libsignal_service::proto::sync_message::fetch_latest::Type as LatestType;
use libsignal_service::proto::sync_message::message_request_response::Type as MessageRequestAction;
use libsignal_service::protocol::ServiceIdKind;
use libsignal_service::push_service::DEFAULT_DEVICE_ID;
use libsignal_service::sender::SendMessageResult;
use libsignal_service::sender::ThreadIdentifier;
use libsignal_service::websocket::registration::RegistrationMethod;
use libsignal_service::websocket::{Identified, Unidentified};
use qmetaobject::QMetaType;
use qttypes::QVariantMap;
use tracing_futures::Instrument;
use uuid::Uuid;
use whisperfish_store::TrustLevel;

use tokio::sync::watch;
use whisperfish_store::millis_to_naive_chrono;
use whisperfish_store::naive_chrono_rounded_down;
use whisperfish_store::naive_chrono_to_millis;
use whisperfish_store::orm;
use whisperfish_store::orm::MessageType;
use whisperfish_store::orm::SessionType;
use whisperfish_store::orm::StoryType;
use whisperfish_store::orm::shorten;
use zkgroup::profiles::ProfileKey;

use super::message_expiry::ExpiredMessagesStream;
use crate::config::SettingsBridge;
use crate::gui::StorageReady;
#[cfg(feature = "calling")]
use crate::model::Calls;
use crate::model::DeviceModel;
use crate::model::typing::TypingEvent;
use crate::platform::QmlApp;
use crate::store::AciOrPniStorage;
use crate::store::Storage;
use crate::store::observer::{Relation, Subject};
use crate::store::orm::UnidentifiedAccessMode;
use crate::worker::client::dme::NoSenderKeyDme;
use crate::worker::client::early_receipt_cache::CachedReceipt;
use crate::worker::client::unidentified::CertType;
use crate::worker::profile_refresh::ProfileUpdater;
use actix::prelude::*;
use anyhow::Context;
#[cfg(feature = "calling")]
pub use call::*;
use chrono::prelude::*;
use futures::prelude::*;
use libsignal_service::AccountManager;
use libsignal_service::configuration::SignalServers;
use libsignal_service::content::DataMessageFlags;
use libsignal_service::content::sync_message::Request as SyncRequest;
use libsignal_service::content::{
    ContentBody, DataMessage, GroupContextV2, Metadata, Reaction, TypingMessage, sync_message,
};
use libsignal_service::prelude::*;
use libsignal_service::proto::ReceiptMessage;
use libsignal_service::proto::receipt_message::Type as ReceiptType;
use libsignal_service::proto::typing_message::Action;
use libsignal_service::protocol::{self, *};
use libsignal_service::push_service::ServiceIds;
use libsignal_service::sender::AttachmentSpec;
use libsignal_service::websocket::SignalWebSocket;
use libsignal_service::websocket::account::{AccountAttributes, DeviceCapabilities};
use libsignal_service::websocket::registration::{
    RegistrationSessionMetadataResponse, VerificationTransport, VerifyAccountResponse,
};
use phonenumber::PhoneNumber;
use qmeta_async::with_executor;
use qmetaobject::prelude::*;
use qttypes::QVariantList;
use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::TryFrom;
use std::convert::TryInto;
use std::fmt::{Display, Error, Formatter};
use std::fs::remove_file;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sync_message::request::Type as RequestType;

// Maximum theoretical TypingMessage send rate,
// plus some change for Reaction messages etc.
const TM_MAX_RATE: f32 = 30.0; // messages per minute
const TM_CACHE_CAPACITY: f32 = 5.0; // 5 min
const TM_CACHE_TRESHOLD: f32 = 4.5; // 4 min 30 sec

// Rate limiting for session reset NullMessages
// Following Signal Android's default of 1 hour between resets
// Note: Android saves reset time per-device, not per-recipient
const SESSION_RESET_INTERVAL: chrono::Duration = chrono::Duration::seconds(3600); // 1 hour

#[derive(Debug)]
pub struct NewAttachment {
    pub path: String,
    pub mime_type: String,
}

#[derive(Debug, Message)]
#[rtype(result = "()")]
pub struct Reconnected {
    pub ws: std::sync::Weak<SignalWebSocket<Identified>>,
}

#[derive(actix::Message, Debug)]
#[rtype(result = "()")]
pub struct QueueMessage {
    pub session_id: i32,
    pub message: String,
    pub attachments: Vec<NewAttachment>,
    pub quote: i32,
    pub is_voice_note: bool,
}

impl Display for QueueMessage {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(
            f,
            "QueueMessage {{ session_id: {}, message: \"{}\", quote: {}, attachments: \"{:?}\", is_voice_note: {} }}",
            &self.session_id,
            shorten(&self.message, 9),
            &self.quote,
            &self.attachments,
            &self.is_voice_note,
        )
    }
}

#[derive(actix::Message, Debug)]
#[rtype(result = "()")]
pub struct QueueExpiryUpdate {
    pub session_id: i32,
    pub expires_in: Option<Duration>,
}

impl Display for QueueExpiryUpdate {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        write!(
            f,
            "QueueExpiryMessage {{ session_id: {}, expires_in: \"{}\" }}",
            &self.session_id,
            match &self.expires_in {
                Some(d) => format!("Some({}s)", d.as_secs()),
                _ => "None".into(),
            },
        )
    }
}

#[derive(Message)]
#[rtype(result = "()")]
/// Enqueue a message on socket by message id.
///
/// This will construct a DataMessage, and pass it to a DeliverMessage
pub struct SendMessage(pub i32);

/// Delivers a constructed `T: Into<ContentBody>` to a session.
///
/// Returns true when delivered via unidentified sending.
#[derive(Message)]
#[rtype(result = "Result<Vec<SendMessageResult>, anyhow::Error>")]
struct DeliverMessage<T> {
    content: T,
    timestamp: u64,
    online: bool,
    for_story: bool,
    destination: DeliveryRecipient,
}

#[allow(clippy::large_enum_variant)]
enum DeliveryRecipient {
    Session(SessionType),
    ServiceId(ServiceId),
}

impl From<SessionType> for DeliveryRecipient {
    fn from(value: SessionType) -> Self {
        DeliveryRecipient::Session(value)
    }
}

impl From<ServiceId> for DeliveryRecipient {
    fn from(value: ServiceId) -> Self {
        DeliveryRecipient::ServiceId(value)
    }
}

#[derive(Message)]
#[rtype(result = "Result<(), MessageSenderError>")]
struct DeliverSyncMessage(SyncMessage);

#[derive(actix::Message)]
#[rtype(result = "()")]
/// Send a notification that we're typing on a certain session.
pub struct SendTypingNotification {
    pub session_id: i32,
    pub is_start: bool,
}

#[derive(Message)]
#[rtype(result = "()")]
struct ReactionSent {
    message_id: i32,
    sender_id: i32,
    emoji: String,
    remove: bool,
    timestamp: NaiveDateTime,
}

#[derive(Message)]
#[rtype(result = "usize")]
pub struct CompactDb;

#[derive(Message)]
#[rtype(result = "()")]
/// Reset a session with a protocol address
pub enum ResetSession {
    Device(ProtocolAddress),
    Session(ServiceId),
    Recipient(i32),
}

#[derive(Debug, Message)]
#[rtype(result = "()")]
/// Process a cached receipt for a message that has now been received.
pub struct ProcessCachedReceipts {
    pub timestamp: u64,
    pub message_id: i32,
    pub sender: ServiceId,
    pub session_id: i32,
}

#[derive(QObject, Default)]
#[allow(non_snake_case)]
pub struct ClientWorker {
    base: qt_base_class!(trait QObject),
    messageReceived: qt_signal!(sid: i32, mid: i32),
    messageReactionReceived: qt_signal!(sid: i32, mid: i32),
    attachmentDownloaded: qt_signal!(sid: i32, mid: i32),
    attachmentDownloadProgress: qt_signal!(sid: i32, mid: i32, progress: usize),
    messageReceipt: qt_signal!(sid: i32, mid: i32),
    queueEmptyChanged: qt_signal!(),
    notifyMessage: qt_signal!(data: QVariantMap),
    promptResetPeerIdentity: qt_signal!(),
    messageSent: qt_signal!(sid: i32, mid: i32, message: QString),
    messageNotSent: qt_signal!(sid: i32, mid: i32),
    closeNotification: qt_signal!(sid: i32, mid: i32),
    proofRequested: qt_signal!(token: QString, kind: QString),
    proofCaptchaResult: qt_signal!(success: bool),

    search: qt_method!(fn(&self, search_text: String, session_id: i32)),
    clearSearch: qt_method!(fn(&self)),
    searchResults: qt_property!(QVariantList; NOTIFY searchResultsChanged),
    searchResultsChanged: qt_signal!(),

    send_typing_notification: qt_method!(fn(&self, id: i32, is_start: bool)),
    submit_proof_captcha: qt_method!(fn(&self, token: String, response: String)),

    #[cfg(feature = "voice-note-transcription")]
    transcribeVoiceNote: qt_method!(fn(&self, message_id: i32)),

    connected: qt_property!(bool; NOTIFY connectedChanged),
    queueEmpty: qt_property!(bool; NOTIFY queueEmptyChanged),
    connectedChanged: qt_signal!(),

    actor: Option<Addr<ClientActor>>,
    device_model: Option<QObjectBox<DeviceModel>>,

    // Linked device management
    link_device: qt_method!(fn(&self, tsurl: String)),
    unlink_device: qt_method!(fn(&self, id: i32)),
    reload_linked_devices: qt_method!(fn(&self)),
    renameLinkedDevice: qt_method!(fn(&self, device_id: i32, device_name: String)),

    compact_db: qt_method!(fn(&self)),

    refresh_group_v2: qt_method!(fn(&self, session_id: usize)),

    fetchAttachment: qt_method!(fn(&self, attachment_id: i32)),
    delete_file: qt_method!(fn(&self, file_name: String)),
    startMessageExpiry: qt_method!(fn(&self, message_id: i32)),

    reconnect: qt_method!(fn(&self)),

    refresh_profile: qt_method!(fn(&self, recipient_id: i32)),
    upload_profile: qt_method!(
        fn(&self, given_name: String, family_name: String, about: String, emoji: String)
    ),

    mark_messages_read: qt_method!(fn(&self, msg_id_list: QVariantList)),

    linkRecipient: qt_method!(fn(&self, recipient_id: i32, external_id: String)),
    unlinkRecipient: qt_method!(fn(&self, recipient_id: i32)),

    sendConfiguration: qt_method!(fn(&self)),
    handleMessageRequest: qt_method!(fn(&self, recipient_aci: String, action: String)),

    updateAnnouncementsOnlyMode: qt_method!(fn(&self, group_id: String, enabled: bool)),
}

/// State machine for keeping track of initial envelope delivery
///
/// On initial connect, Signal sends us a dump of all envelopes that are in the queue,
/// followed by a "done" signal.  We need to keep track of which envelopes we've decrypted and
/// processed, so that we can forward the "done" Signal to QML, to display the final notification.
///
/// All envelopes are identified by their server GUID, and initially stored in the `Processing` state.
/// When the "done" signal is received, we transition to the `SignalSeen` state, and we stop adding
/// any new envelopes to the state machine.  We then wait for all envelopes to be processed,
/// and move to the `Done` state when the last envelope is processed.  If they all were processed
/// before the signal arrived, the signal moves us to `Done` directly.
#[derive(Default)]
enum QueueProcessState {
    #[default]
    Starting,
    Processing {
        expected_envelopes: Vec<Uuid>,
    },
    SignalSeen {
        expected_envelopes: Vec<Uuid>,
    },
    Done,
}

impl std::fmt::Debug for QueueProcessState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Starting => f.write_str("Starting"),
            Self::Processing { expected_envelopes } => f
                .debug_struct("Processing")
                .field("expected_envelopes.len()", &expected_envelopes.len())
                .finish(),
            Self::SignalSeen { expected_envelopes } => f
                .debug_struct("SignalSeen")
                .field("expected_envelopes.len()", &expected_envelopes.len())
                .finish(),
            Self::Done => f.write_str("Done"),
        }
    }
}

impl QueueProcessState {
    #[tracing::instrument(level = "trace")]
    fn observe_guid(&mut self, envelope: Uuid) {
        match self {
            Self::Starting => {
                *self = Self::Processing {
                    expected_envelopes: vec![envelope],
                };
            }
            Self::Processing { expected_envelopes } => {
                expected_envelopes.push(envelope);
            }
            Self::SignalSeen { .. } | Self::Done => {
                // no-op
            }
        }

        tracing::trace!(new_state = ?self);
    }

    #[tracing::instrument(level = "trace")]
    fn processed_guid(&mut self, processed_envelope: Uuid) {
        match self {
            Self::SignalSeen { expected_envelopes } => {
                expected_envelopes.retain(|e| *e != processed_envelope);
                if expected_envelopes.is_empty() {
                    *self = Self::Done;
                }
            }
            Self::Processing { expected_envelopes } => {
                expected_envelopes.retain(|e| *e != processed_envelope);
            }
            _ => {}
        }

        tracing::trace!(new_state = ?self);
    }

    #[tracing::instrument(level = "trace")]
    fn observe_signal(&mut self) {
        match self {
            Self::Processing { expected_envelopes } if expected_envelopes.is_empty() => {
                *self = Self::Done
            }
            Self::Processing { expected_envelopes } => {
                *self = Self::SignalSeen {
                    expected_envelopes: std::mem::take(expected_envelopes),
                };
            }
            Self::Starting => *self = Self::Done,
            _ => {}
        }

        tracing::trace!(new_state = ?self);
    }

    fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }
}

/// ClientActor keeps track of the connection state.
pub struct ClientActor {
    inner: QObjectBox<ClientWorker>,
    #[cfg(feature = "calling")]
    calls_model: QObjectBox<Calls>,

    migration_state: MigrationCondVar,

    unidentified_certificates: unidentified::UnidentifiedCertificates,
    credentials: Option<ServiceCredentials>,
    self_aci: Option<Aci>,
    self_pni: Option<Pni>,
    storage: Option<Storage>,
    config: std::sync::Arc<crate::config::SignalConfig>,
    identified_websocket: watch::Sender<Option<std::sync::Arc<SignalWebSocket<Identified>>>>,
    unauthenticated_service: Option<PushService>,
    authenticated_service: Option<PushService>,

    message_stream_handle: Option<SpawnHandle>,

    transient_timestamps: HashSet<u64>,
    initial_queue_process_state: QueueProcessState,

    #[cfg(feature = "voice-note-transcription")]
    voice_note_transcription_queue: voice_note_transcription::VoiceNoteTranscriptionQueue,
    attachment_resize_queue: resize_image::AttachmentResizeQueue,

    early_receipt_cache: EarlyReceiptCache,

    /// GroupV2 ids for which a full `RequestGroupV2Info` refresh is already in
    /// flight, used to dedup the self-healing revision-check path.
    group_refresh_in_flight: HashSet<[u8; 32]>,

    /// Last dispatch time of a DME (DecryptionErrorMessage / retry receipt) per
    /// (sender ServiceId, sender device id, sender-key distribution id). Used
    /// to rate-limit the outgoing DME on `NoSenderKeyState` so a single broken
    /// sender key only kicks one DME per [`SESSION_RESET_INTERVAL`] window.
    pub(crate) last_dme_dispatch: HashMap<(ServiceId, DeviceId, Uuid), DateTime<Utc>>,

    start_time: DateTime<Local>,

    profile_updater: Option<Addr<ProfileUpdater>>,
    message_expiry_notification_handle: Option<tokio::sync::mpsc::UnboundedSender<()>>,

    registration_session: Option<RegistrationSessionMetadataResponse>,

    settings: SettingsBridge,

    #[cfg(feature = "calling")]
    call_state: Option<call::WhisperfishCallManager>,
}

fn whisperfish_device_capabilities() -> DeviceCapabilities {
    DeviceCapabilities {
        storage: false,
        transfer: false,
        attachment_backfill: false,
        spqr: true,
        profiles_v2: false,
        username_change_sync_message: true,
    }
}

pub enum Notification {
    Message,
    AudioCall,
    VideoCall,
}

pub fn message_notification(
    notification_type: Notification,
    session: orm::Session,
    sender_recipient: Option<orm::Recipient>,
    message_id: Option<i32>,
    message_text: Option<String>,
) -> QVariantMap {
    let mut notification = QVariantMap::default();

    let session_name = match &session.r#type {
        SessionType::GroupV1(group) => {
            notification.insert("isGroup".into(), QVariant::from(true));
            notification.insert("groupId".into(), group.id.to_qvariant());
            group.name.to_qvariant()
        }
        SessionType::GroupV2(group) => {
            notification.insert("isGroup".into(), QVariant::from(true));
            notification.insert("groupId".into(), group.id.to_qvariant());
            group.name.to_qvariant()
        }
        SessionType::DirectMessage(recipient) => {
            notification.insert("isGroup".into(), QVariant::from(false));
            if let Some(uuid) = recipient.uuid {
                notification.insert("sessionUuid".into(), uuid.to_string().to_qvariant());
            }
            if let Some(e164) = recipient.e164.as_ref() {
                notification.insert("sessionE164".into(), e164.to_string().to_qvariant());
            }
            if let Some(external_id) = recipient.external_id.as_ref() {
                notification.insert("sessionExternalId".into(), external_id.to_qvariant());
            }
            match &recipient.profile_joined_name {
                Some(name) => name.to_qvariant(),
                None => recipient.e164_or_address().to_qvariant(),
            }
        }
    };

    let sender_name = QString::from(
        sender_recipient
            .as_ref()
            .map(|x| x.name().as_ref().to_string())
            .unwrap_or_default(),
    );
    let sender_e164 = QString::from(
        sender_recipient
            .as_ref()
            .map(|x| x.e164_or_address().to_string())
            .unwrap_or_default(),
    );
    let message_text = QString::from(message_text.unwrap_or_default());
    let message_id = message_id.unwrap_or(-1);

    notification.insert("sessionId".into(), QVariant::from(session.id));
    notification.insert("messageId".into(), QVariant::from(message_id));
    // TODO: this sessionName thing is an old artifact, refactor the JS side to not use it anymore?
    notification.insert("sessionName".into(), session_name);
    notification.insert("senderName".into(), sender_name.to_qvariant());
    notification.insert("senderE164".into(), sender_e164.to_qvariant());

    // JS object contains either "message" or "isVideoCall"
    match notification_type {
        Notification::Message => {
            notification.insert("message".into(), message_text.to_qvariant());
            tracing::debug!(
                "New message notification: session {}, sender '{}', message '{}'",
                session.id,
                sender_name,
                message_text
            );
        }
        Notification::AudioCall => {
            notification.insert("isVideoCall".into(), QVariant::from(false));
            tracing::debug!(
                "New missed call notification: session {}, caller '{}'",
                session.id,
                sender_name,
            );
        }
        Notification::VideoCall => {
            notification.insert("isVideoCall".into(), QVariant::from(true));
            tracing::debug!(
                "New missed video call notification: session {}, caller '{}'",
                session.id,
                sender_name,
            );
        }
    }

    notification
}

impl ClientActor {
    pub fn new(
        app: &mut QmlApp,
        config: std::sync::Arc<crate::config::SignalConfig>,
    ) -> Result<Self, anyhow::Error> {
        let inner = QObjectBox::new(ClientWorker::default());
        let device_model = QObjectBox::new(DeviceModel::default());

        #[cfg(feature = "calling")]
        let calls_model = QObjectBox::new(Calls::new());

        app.set_object_property("ClientWorker".into(), inner.pinned());
        app.set_object_property("DeviceModel".into(), device_model.pinned());
        #[cfg(feature = "calling")]
        app.set_object_property("calls".into(), calls_model.pinned());

        inner.pinned().borrow_mut().device_model = Some(device_model);

        let transient_timestamps: HashSet<u64> =
            HashSet::with_capacity((TM_CACHE_CAPACITY * TM_MAX_RATE) as _);

        Ok(Self {
            inner,
            #[cfg(feature = "calling")]
            calls_model,
            migration_state: MigrationCondVar::new(),
            unidentified_certificates: UnidentifiedCertificates::default(),
            credentials: None,
            self_aci: None,
            self_pni: None,
            storage: None,
            config,
            identified_websocket: watch::channel(None).0,
            authenticated_service: None,
            unauthenticated_service: None,

            message_stream_handle: None,

            transient_timestamps,
            initial_queue_process_state: QueueProcessState::Starting,

            #[cfg(feature = "voice-note-transcription")]
            voice_note_transcription_queue:
                voice_note_transcription::VoiceNoteTranscriptionQueue::default(),
            attachment_resize_queue: resize_image::AttachmentResizeQueue::default(),

            early_receipt_cache: EarlyReceiptCache::new(),

            group_refresh_in_flight: Default::default(),

            last_dme_dispatch: Default::default(),

            start_time: Local::now(),

            profile_updater: None,
            message_expiry_notification_handle: None,

            registration_session: None,

            settings: SettingsBridge::default(),

            #[cfg(feature = "calling")]
            call_state: None,
        })
    }

    pub fn profile_updater(&mut self) -> Addr<ProfileUpdater> {
        self.profile_updater.clone().unwrap_or_else(|| {
            ProfileUpdater::new(
                self.storage.clone().expect("initialized storage"),
                self.self_aci.expect("self-aci set"),
                self.identified_websocket
                    .borrow()
                    .as_ref()
                    .map(std::sync::Arc::downgrade)
                    .unwrap_or_default(),
                self.signal_server(),
            )
            .start()
        })
    }

    fn service_ids(&self) -> Option<ServiceIds> {
        Some(ServiceIds {
            aci: self.config.get_aci()?,
            pni: self.config.get_pni()?,
        })
    }

    fn user_agent(&self) -> String {
        crate::user_agent()
    }

    fn unauthenticated_service(&mut self) -> PushService {
        if let Some(u_service) = &self.unauthenticated_service {
            return u_service.clone();
        }
        let u_service = PushService::new(self.signal_server(), None, self.user_agent());
        self.unauthenticated_service = Some(u_service.clone());
        u_service
    }

    /// Panics if no authentication credentials are set.
    fn authenticated_service(&mut self) -> PushService {
        if let Some(i_service) = &self.authenticated_service {
            return i_service.clone();
        }
        let i_service = PushService::new(
            self.signal_server(),
            Some(self.credentials.clone().unwrap()),
            self.user_agent(),
        );
        self.authenticated_service = Some(i_service.clone());
        i_service
    }

    fn identified_websocket(
        &self,
    ) -> impl Future<Output = Result<SignalWebSocket<Identified>, ServiceError>> + use<> {
        // Subscribe to the watch channel; does not borrow &self.
        let mut rx = self.identified_websocket.subscribe();
        async move {
            // wait_for will immediately return if the WS is available, or will wait for an
            // established connection to appear
            let guard = rx
                .wait_for(|v| v.is_some())
                .await
                .map_err(|_| ServiceError::IO(std::io::Error::other("websocket channel closed")))?;

            Ok(guard
                .as_ref()
                // the rx.wait_for() above asserts `is_some()`, because it returns the exact value
                // which has yielded `is_some()`. Hence, we can expect()/unwrap() it.
                .expect("wait_for(is_some) was checked on the websocket loop")
                .as_ref()
                .clone())
        }
    }

    fn unidentified_websocket(
        &mut self,
    ) -> impl Future<Output = Result<SignalWebSocket<Unidentified>, ServiceError>> + use<> {
        let mut u_service = self.unauthenticated_service();
        async move {
            u_service
                .ws("/v1/websocket/", "/v1/keepalive", &[], None)
                .await
        }
    }

    fn message_sender(
        &mut self,
    ) -> impl Future<Output = Result<MessageSender<AciOrPniStorage>, ServiceError>> + use<> {
        let storage = self.storage.clone().unwrap();
        let service = self.authenticated_service();

        let identified = self.identified_websocket();
        let unidentified = self.unidentified_websocket();
        let cipher = self.cipher(ServiceIdKind::Aci);
        let local_aci = self.self_aci.unwrap();
        let local_pni = self.self_pni.unwrap();
        let device_id = self.config.get_device_id();

        async move {
            let identified = identified.await?;
            let unidentified = unidentified.await?;

            let aci_key = storage
                .aci_storage()
                .get_identity_key_pair()
                .await
                .expect("aci identity set");
            let pni_key = storage
                .pni_storage()
                .get_identity_key_pair()
                .await
                .map_err(|_e| {
                    tracing::warn!(
                        "PNI identity key pair not set. Assuming PNI is not initialized."
                    );
                })
                .ok();

            Ok(MessageSender::new(
                identified,
                unidentified,
                service,
                cipher,
                storage.aci_or_pni(ServiceIdKind::Aci), // In what cases do we use the
                local_aci,
                local_pni,
                aci_key,
                pni_key,
                device_id,
            ))
        }
    }

    fn signal_server(&self) -> SignalServers {
        self.config.get_signal_server()
    }

    pub fn clear_transient_timstamps(&mut self) {
        if self.transient_timestamps.len() > (TM_CACHE_CAPACITY * TM_MAX_RATE) as usize {
            // slots / slots_per_minute = minutes
            const DURATION: u64 = (TM_CACHE_TRESHOLD * 60.0 * 1000.0) as _;
            let limit = (Utc::now().timestamp_millis() as u64) - DURATION;

            let len_before = self.transient_timestamps.len();
            self.transient_timestamps.retain(|t| *t > limit);
            tracing::trace!(
                "Removed {}/{} cached transient timestamps",
                len_before - self.transient_timestamps.len(),
                self.transient_timestamps.len()
            );
        }
    }

    #[tracing::instrument(level = "debug", skip(self, ctx, message, metadata))]
    pub fn handle_needs_delivery_receipt(
        &mut self,
        ctx: &mut <Self as Actor>::Context,
        message: &DataMessage,
        metadata: &Metadata,
    ) -> Option<()> {
        let content = ReceiptMessage {
            r#type: Some(ReceiptType::Delivery as _),
            timestamp: vec![message.timestamp?],
        };

        let storage = self.storage.as_ref().unwrap();

        let session_type = SessionType::DirectMessage(
            storage
                .fetch_recipient(&metadata.sender)
                .expect("needs-receipt sender recipient"),
        );

        ctx.notify(DeliverMessage {
            content,
            timestamp: Utc::now().timestamp_millis() as u64,
            destination: session_type.into(),
            online: false,
            for_story: false,
        });

        Some(())
    }

    /// Sync read receipt messages to other devices.
    /// Send `ReceiptMessage` to recipients, if the option is enabled in settings
    pub fn handle_needs_read_receipts(
        &mut self,
        ctx: &mut <Self as Actor>::Context,
        message_ids: Vec<i32>,
        read_receipts_enabled: bool,
    ) {
        let storage = self.storage.as_ref().unwrap();

        // Process only common incoming messages.
        let mut messages = storage.fetch_messages_by_ids(message_ids);
        messages.retain(|m| m.message_type.is_none());

        // Fetch sender / send-to recipients in a batch
        let mut recipients: HashMap<i32, orm::Recipient> = HashMap::new();
        for m in messages.iter() {
            if let Some(r_id) = m.sender_recipient_id {
                recipients.entry(r_id).or_insert_with(|| {
                    storage
                        .fetch_recipient_by_id(r_id)
                        .expect("existing sender recipient for message")
                });
            }
        }

        tracing::trace!(
            "Sending read receipts for {} messages from {} senders",
            messages.len(),
            recipients.len()
        );

        // Sync to own devices.
        let read: Vec<Read> = messages
            .iter()
            .filter_map(|m| {
                let r_id = m.sender_recipient_id?;
                let recipient = recipients.get(&r_id)?;
                let uuid = recipient.uuid;
                Some(Read {
                    sender_aci: uuid.map(|u| u.to_string()),
                    sender_aci_binary: uuid.map(|u| u.as_bytes().to_vec()),
                    timestamp: Some(m.server_timestamp.and_utc().timestamp_millis() as u64),
                })
            })
            .collect();
        let sync = SyncMessage {
            read,
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        ctx.notify(DeliverSyncMessage(sync));

        // Always send the receipts to the *sender*, not to the group.
        if read_receipts_enabled {
            let mut by_sender: HashMap<i32, Vec<u64>> = HashMap::new();
            for m in messages.iter() {
                if let Some(r_id) = m.sender_recipient_id {
                    by_sender
                        .entry(r_id)
                        .or_default()
                        .push(m.server_timestamp.and_utc().timestamp_millis() as u64);
                }
            }

            for (r_id, timestamp) in by_sender {
                let recipient = match recipients.get(&r_id) {
                    Some(r) => r,
                    None => continue,
                };

                let content = ReceiptMessage {
                    r#type: Some(ReceiptType::Read as _),
                    timestamp,
                };

                ctx.notify(DeliverMessage {
                    content,
                    timestamp: Utc::now().timestamp_millis() as u64,
                    destination: DeliveryRecipient::ServiceId(
                        recipient
                            .to_service_address()
                            .expect("recipient service address in receipt DeliverMessage"),
                    ),
                    online: false,
                    for_story: false,
                });
            }
        }
    }

    /// Process incoming message from Signal
    ///
    /// Return true if the message was valid and well-formed.
    ///
    /// TODO: consider putting this as an actor `Handle<>` implementation instead.
    #[tracing::instrument(
        level = "debug",
        skip(self, ctx, source_phonenumber, source_addr, msg, sync_sent, metadata),
        fields(
            source_phonenumber = %source_phonenumber.as_ref().map(|p| p.to_string()).as_deref().unwrap_or("None"),
            source_addr = %source_addr.as_ref().map(ServiceId::service_id_string).as_deref().unwrap_or("None"),
            is_edit = %edit.is_some(),
        ),
    )]
    #[allow(clippy::too_many_arguments)]
    pub fn handle_message(
        &mut self,
        ctx: &mut <Self as Actor>::Context,
        // XXX: remove this argument
        source_phonenumber: Option<PhoneNumber>,
        source_addr: Option<ServiceId>,
        msg: &DataMessage,
        sync_sent: Option<Sent>,
        metadata: &Metadata,
        edit: Option<NaiveDateTime>,
    ) -> bool {
        let mut is_valid = true;
        // TODO: use the server_timestamp for whatever it's useful/correct!
        let client_timestamp = metadata.client_timestamp.timestamp_millis() as u64;
        let is_sync_sent = sync_sent.is_some();

        let mut storage = self.storage.clone().expect("storage");
        let self_recipient = storage.fetch_self_recipient().expect("self recipient");

        let sender_recipient = if source_phonenumber.is_some() || source_addr.is_some() {
            Some(storage.merge_and_fetch_recipient(
                source_phonenumber.clone(),
                source_addr.map(Aci::try_from).transpose().ok().flatten(),
                source_addr.map(Pni::try_from).transpose().ok().flatten(),
                crate::store::TrustLevel::Certain,
            ))
        } else {
            tracing::warn!("merge_and_fetch_recipient below will crash");
            None
        };

        let flags = msg
            .flags()
            .try_into()
            .expect("Message flags doesn't fit into i32");

        if (source_phonenumber.is_some() || source_addr.is_some())
            && !is_sync_sent
            && let Some(key) = msg.profile_key.as_deref()
        {
            let (recipient, was_updated) = storage.update_profile_key(
                source_phonenumber.clone(),
                source_addr,
                key,
                crate::store::TrustLevel::Certain,
            );
            if was_updated {
                ctx.notify(RefreshProfile::ByRecipientId(recipient.id));
            }
        }

        if !msg.preview.is_empty() {
            tracing::warn!(
                "Message contains preview data, which is not yet saved nor displayed. Please upvote issue #695"
            );
        }

        // Determine the message type and text body contents.
        // Message is visibly inserted to chat if MessageType is set
        // and/or alternative (i.e. placeholder) body text is given.
        let (mut message_type, mut alt_body) = if flags & DataMessageFlags::ProfileKeyUpdate as i32
            != 0
        {
            (Some(MessageType::ProfileKeyUpdate), None)
        } else if flags & DataMessageFlags::ExpirationTimerUpdate as i32 != 0 {
            (Some(MessageType::ExpirationTimerUpdate), Some("".into()))
        } else if let Some(reaction) = &msg.reaction {
            match storage.process_reaction(
                sender_recipient.as_ref().unwrap_or(&self_recipient),
                msg,
                reaction,
            ) {
                Ok(Some((message, session))) => {
                    tracing::debug!("Reaction saved for message {}/{}", session.id, message.id);
                    self.inner
                        .pinned()
                        .borrow_mut()
                        .messageReactionReceived(session.id, message.id);
                }
                Ok(None) => {
                    tracing::error!("No message or session for reaction, dropping silently (#260)");
                    is_valid = false;
                }
                Err(e) => {
                    tracing::error!("Could not process reaction: {e}");
                    is_valid = false;
                }
            }
            (None, None)
        } else if let Some(sticker) = &msg.sticker {
            tracing::warn!(
                "Received a sticker, but they are currently unsupported. Please upvote issue #14."
            );
            tracing::trace!("{:?}", sticker);
            (
                Some(MessageType::Sticker),
                Some(sticker.emoji.as_ref().unwrap().to_owned()),
            )
        } else if msg.payment.is_some() {
            // TODO: Save some info about payments?
            (Some(MessageType::Payment), Some("".into()))
        } else if msg.group_call_update.is_some() {
            (Some(MessageType::GroupCallUpdate), Some("".into()))
        } else if !msg.contact.is_empty() {
            (Some(MessageType::Contact), Some("".into()))
        } else if let Some(msg_delete) = &msg.delete {
            if let Some(target_sent_timestamp) =
                msg_delete.target_sent_timestamp.map(millis_to_naive_chrono)
            {
                let db_message = storage.fetch_message_by_timestamp(target_sent_timestamp);
                if let Some(db_message) = db_message {
                    let db_sender_rcpt = db_message.sender_recipient_id;
                    let msg_sender_rcpt = sender_recipient.as_ref().map(|r| r.id);
                    if is_sync_sent || db_sender_rcpt == msg_sender_rcpt {
                        storage.delete_message(db_message.id);
                        self.inner
                            .pinned()
                            .borrow_mut()
                            .closeNotification(db_message.session_id, db_message.id);
                    } else {
                        tracing::warn!(
                            "Received a delete message from a different user, ignoring it."
                        );
                        is_valid = false;
                    }
                } else {
                    tracing::warn!(
                        "Message {} not found for deletion!",
                        naive_chrono_to_millis(target_sent_timestamp)
                    );
                    is_valid = false;
                }
            } else {
                tracing::error!("Delete message without timestamp");
                is_valid = false;
            };
            (None, None)
        }
        // TODO: Add more message types
        else {
            (None, None)
        };

        let session = if let Some(group_v2) = msg.group_v2.as_ref() {
            let Some(master_key) = group_v2.master_key.as_ref() else {
                tracing::error!("Group message without master key");
                return false;
            };
            if master_key.len() != zkgroup::GROUP_MASTER_KEY_LEN {
                tracing::error!("Group message with invalid master key");
                return false;
            }
            let mut key_stack = [0u8; zkgroup::GROUP_MASTER_KEY_LEN];
            key_stack.clone_from_slice(master_key);
            let key = GroupMasterKey::new(key_stack);

            let store_v2 = crate::store::GroupV2 {
                secret: GroupSecretParams::derive_from_master_key(key),
                revision: group_v2.revision(),
            };

            let group_existed = storage.group_v2_exists(&store_v2);
            let session = storage.fetch_or_insert_session_by_group_v2(&store_v2);

            if group_existed {
                if group_v2.group_change.is_some() {
                    if let Some(t) = message_type.as_ref() {
                        tracing::warn!(
                            "Overwriting message type from {t:?} to {:?}",
                            MessageType::GroupChange
                        );
                    }
                    message_type = Some(MessageType::GroupChange);
                    ctx.notify(GroupV2Update(group_v2.clone(), session.clone()));
                } else {
                    // Ordinary chat message in a known group. Self-heal when local group
                    // state is out of sync. Two triggers, deduped through a single
                    // refresh dispatch via `group_refresh_in_flight`:
                    //   1. The sender's revision is newer than ours (we missed a change).
                    //   2. The sender is not recorded locally as a full member — a regular
                    //      group DataMessage can only originate from a full member
                    //      server-side, so a missing membership row means our state is
                    //      behind (e.g. crash mid-update). Pending, requesting, banned, and
                    //      entirely-unknown senders are all caught the same way: none of
                    //      them can legitimately send a regular group message.
                    let group_id = store_v2.secret.get_group_identifier();

                    let local_revision = session.unwrap_group_v2().revision as u32;
                    let incoming_revision = store_v2.revision;
                    let revision_stale = incoming_revision > local_revision;

                    // The membership backstop only applies to inbound messages
                    // (sync-sent messages carry the destination, not a member).
                    let member_missing = if revision_stale || is_sync_sent {
                        false
                    } else {
                        sender_recipient
                            .as_ref()
                            .map(|r| {
                                let gid_hex = hex::encode(group_id);
                                storage.fetch_group_v2_member(&gid_hex, r.id).is_none()
                            })
                            .unwrap_or(false)
                    };

                    if (revision_stale || member_missing)
                        && !self.group_refresh_in_flight.contains(&group_id)
                    {
                        if revision_stale {
                            tracing::info!(
                                local_revision,
                                incoming_revision,
                                "Incoming group message carries a newer revision than local \
                                 state; requesting full group refresh."
                            );
                        } else {
                            tracing::info!(
                                "Sender not recorded as a group member locally; \
                                 requesting full group refresh."
                            );
                        }
                        self.group_refresh_in_flight.insert(group_id);
                        ctx.notify(RequestGroupV2Info(store_v2.clone(), key_stack));
                    }
                }
            } else {
                tracing::info!(
                    "We don't know this group. We'll request it's structure from the server."
                );
                ctx.notify(RequestGroupV2Info(store_v2.clone(), key_stack));
            }
            session
        } else {
            let recipient = storage.merge_and_fetch_recipient(
                source_phonenumber.clone(),
                source_addr.map(Aci::try_from).transpose().ok().flatten(),
                source_addr.map(Pni::try_from).transpose().ok().flatten(),
                TrustLevel::Certain,
            );
            let mut session = storage.fetch_or_insert_session_by_recipient_id(recipient.id);
            let expire_timer = msg.expire_timer.filter(|&v| v > 0);
            storage.update_expiration_timer(&session, expire_timer, msg.expire_timer_version);
            session.expire_timer_version = msg.expire_timer_version() as i32;
            session.expiring_message_timeout = expire_timer.map(|v| Duration::from_secs(v as u64));
            session
        };

        // Make sure attachment message without text gets inserted
        if !msg.attachments.is_empty() && alt_body.is_none() {
            alt_body = Some("".into());
        }

        let Some(body) = msg.body.as_ref().or(alt_body.as_ref()) else {
            tracing::debug!("Message without body, nothing to insert.");
            return is_valid;
        };

        if msg.body.is_some() && message_type.is_some() {
            tracing::warn!("Service message contains body text. Saving anyway.");
        }

        let is_unidentified = if let (Some(sent), Some(source_addr)) = (&sync_sent, &source_addr) {
            sent.unidentified_status.iter().any(|x| {
                x.unidentified() && x.parse_destination_service_id().as_ref() == Some(source_addr)
            })
        } else {
            metadata.unidentified_sender
        };

        let mut original_message = None;
        // Some sanity checks
        if let Some(edit) = edit {
            original_message = storage.fetch_message_by_timestamp(edit);
            if let Some(orig) = original_message.as_ref() {
                if orig.sender_recipient_id != sender_recipient.as_ref().map(|x| x.id) {
                    tracing::warn!(
                        "Received an edit for a message that was not sent by the same sender. Ignoring edit, inserting as new."
                    );
                    original_message = None;
                }
            } else {
                tracing::warn!("Received an edit for a message that does not (yet) exist.");
            }
        }

        let body_ranges = crate::store::body_ranges::serialize(&msg.body_ranges);

        if message_type == Some(MessageType::GroupChange) {
            tracing::warn!(
                "Inserting a generic GroupChange message after handling it. This should not happen."
            );
        }

        let timestamp = millis_to_naive_chrono(if is_sync_sent && client_timestamp > 0 {
            client_timestamp
        } else {
            msg.timestamp()
        });

        let new_message = crate::store::NewMessage {
            source_addr,
            text: body.to_owned(),
            flags,
            outgoing: is_sync_sent,
            is_unidentified,
            sent: is_sync_sent,
            timestamp,
            received: false, // This is set true by a receipt handler
            session_id: session.id,
            is_read: is_sync_sent,
            quote_timestamp: msg.quote.as_ref().and_then(|x| x.id),
            expires_in: session.expiring_message_timeout,
            expire_timer_version: session.expire_timer_version,
            expiry_started: sync_sent
                .and_then(|s| s.expiration_start_timestamp)
                .map(millis_to_naive_chrono),
            story_type: StoryType::None,
            server_guid: metadata.server_guid,
            body_ranges,
            message_type,

            edit: original_message.as_ref(),
        };

        let message = storage.create_message(&new_message);

        // Trigger processing of any cached receipts for this newly created message.
        // Only relevant for inbound messages (where source_addr is available).
        if let Some(sender) = source_addr {
            ctx.notify(ProcessCachedReceipts {
                timestamp: naive_chrono_to_millis(timestamp),
                message_id: message.id,
                sender,
                session_id: message.session_id,
            });
        }

        if let Some(h) = self.message_expiry_notification_handle.as_ref() {
            h.send(()).expect("send message expiry notification");
        }

        if self.settings.get_bool("attachment_log") && !msg.attachments.is_empty() {
            tracing::trace!("Logging message to the attachment log");
            // XXX Sync code, but it's not the only sync code in here...
            let mut log = self.attachment_log();

            writeln!(
                log,
                "[{}] {:?} for message ID {}",
                Utc::now(),
                msg,
                message.id
            )
            .expect("write to the attachment log");
        }

        for attachment in &msg.attachments {
            let attachment_id = storage.register_attachment(message.id, attachment.clone());

            if self.settings.get_bool("save_attachments") {
                ctx.notify(FetchAttachment { attachment_id });
            }
        }

        self.inner
            .pinned()
            .borrow_mut()
            .messageReceived(session.id, message.id);

        if !is_sync_sent
            && !session.is_muted
            && self.settings.get_notification_privacy() != "off"
            && sender_recipient.as_ref().map(|x| x.id) != Some(self_recipient.id)
        {
            if let Some(original_message) = original_message {
                self.inner
                    .pinned()
                    .borrow_mut()
                    .closeNotification(original_message.session_id, original_message.id);

                for (rct, rcp) in storage.fetch_reactions_for_message(original_message.id) {
                    // We already have these reactions in the database so there should
                    // not be any errors, and even if so, we can safely ignore them
                    let _ = storage.save_reaction(message.id, rcp.id, rct.emoji, rct.sent_time);
                }
            };

            let notification = message_notification(
                Notification::Message,
                session,
                sender_recipient,
                Some(message.id),
                message.text,
            );
            self.inner.pinned().borrow_mut().notifyMessage(notification);
        }
        is_valid
    }

    fn handle_sync_request(&mut self, meta: Metadata, req: SyncRequest) {
        tracing::trace!("Processing sync request {:?}", req.r#type());

        let local_addr = self.self_aci.unwrap();
        let storage = self.storage.clone().unwrap();
        let sender = self.message_sender();
        let configuration = self.get_configuration();

        actix::spawn(async move {
            let mut sender = sender.await?;
            match req.r#type() {
                RequestType::Unknown => {
                    tracing::warn!("Unknown sync request from {:?}:{}. Please upgrade Whisperfish or file an issue.", meta.sender, meta.sender_device);
                    tracing::trace!("Unknown sync request: {:#?}", req);
                    return Ok(());
                }
                RequestType::Contacts => {
                    use libsignal_service::sender::ContactDetails;
                    // In fact, we should query for registered contacts instead of sessions here.
                    // https://gitlab.com/whisperfish/whisperfish/-/issues/133
                    let recipients: Vec<orm::Recipient> = {
                        use whisperfish_store::schema::recipients::dsl::*;
                        use diesel::prelude::*;
                        let mut db = storage.db();
                        recipients.load(&mut *db)?
                    };

                    let contacts = recipients.into_iter().map(|recipient| {
                            ContactDetails {
                                // XXX: expire timer from dm session
                                number: recipient.e164.as_ref().map(PhoneNumber::to_string),
                                aci: recipient.uuid.as_ref().map(Uuid::to_string),
                                aci_binary: recipient.uuid.as_ref().map(Uuid::as_bytes).map(Vec::from),
                                name: recipient.profile_joined_name.clone(),
                                // XXX other profile stuff
                                ..Default::default()
                            }
                    });

                    sender.send_contact_details(&local_addr.into(), None, contacts, false, true).await?;
                },
                RequestType::Configuration => {
                    sender.send_sync_message(configuration).await?;
                },
                RequestType::Keys => {
                    let aep = storage.fetch_account_entropy_pool();
                    let keys = Keys {
                        account_entropy_pool: aep.map(|p| p.to_string()),
                        media_root_backup_key: None,
                    };
                    sender.send_sync_message(keys).await?;
                }
                RequestType::Blocked => {
                    let blocked_acis = storage.fetch_blocked_acis();
                    let blocked = Blocked {
                        numbers: storage.fetch_blocked_numbers().into_iter().map(|e| e.to_string()).collect_vec(),
                        acis: blocked_acis.iter().map(|e| e.to_string()).collect_vec(),
                        acis_binary: blocked_acis.iter().map(|e| e.as_bytes().to_vec()).collect_vec(),
                        group_ids: Vec::new(), // Group V1
                    };
                    sender.send_sync_message(blocked).await?;
                }
            };

            Ok::<_, anyhow::Error>(())
        }.map(|v| if let Err(e) = v {tracing::error!("{:?} in handle_sync_request()", e)}));
    }

    fn get_configuration(&self) -> Configuration {
        Configuration {
            read_receipts: Some(self.settings.get_enable_read_receipts()),
            unidentified_delivery_indicators: None,
            typing_indicators: Some(self.settings.get_enable_typing_indicators()),
            link_previews: Some(self.settings.get_enable_link_previews()),
        }
    }

    #[tracing::instrument(level = "debug", skip(self, recipient), fields(recipient = recipient.service_id_string()))]
    fn handle_message_not_sealed(&mut self, recipient: ServiceId) {
        // TODO: if the contact should have our profile key already, send it again.
        //       if the contact should not yet have our profile key, this is ok, and we
        //       should offer the user a message request.
        //       Cfr. MessageContentProcessor, grep for handleNeedsDeliveryReceipt.
        tracing::warn!(
            "Received an unsealed message from {:?}. Assert that they have our profile key.",
            recipient
        );
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn handle_message_request_response(&mut self, response: &MessageRequestResponse) -> bool {
        let storage = self.storage.clone().expect("storage initialized");
        if let Some(aci) = response.parse_thread_aci() {
            let addr = ServiceId::Aci(aci);
            match response.r#type() {
                MessageRequestAction::Accept => storage.mark_recipient_accepted(&addr),
                MessageRequestAction::Block => storage.mark_recipient_blocked_by_address(&addr),
                MessageRequestAction::BlockAndDelete => {
                    // Is it a "thread delete" which we don't support yet either?
                    storage.mark_recipient_blocked_by_address(&addr)
                }
                MessageRequestAction::BlockAndSpam => {
                    tracing::warn!(
                        "Reporting spam for groups is not yet implemented. Please upvote bug #392"
                    );
                    storage.mark_recipient_blocked_by_address(&addr)
                }
                _ => {
                    tracing::warn!(
                        "unhandled response type {:?} for {}. Please upvote bug #324",
                        response.r#type(),
                        addr.service_id_string()
                    );
                    return false;
                }
            }
            true
        } else if let Some(group_id) = &response.group_id {
            tracing::warn!(
                "Group message request responses are not yet implemented. {:?}. Please upvote bug #327",
                group_id
            );
            false
        } else {
            tracing::warn!(
                "Unhandle message request response: {:?}. Please upvote bug #324",
                response
            );
            false
        }
    }

    /// Resolve `(recipient, session)` for a typing message and emit the
    /// matching `TypingEvent::Started`/`Stopped` on the typing observer
    /// channel. The typing model owns the expiry; the client is just the
    /// ingress.
    fn handle_typing_message(&self, sender: ServiceId, typing: &TypingMessage) {
        let Some(storage) = self.storage.as_ref() else {
            return;
        };
        let Some(recipient) = storage.fetch_recipient(&sender) else {
            tracing::trace!("No recipient for typing sender {sender:?}; dropping");
            return;
        };
        let group_id = typing.group_id.as_ref().map(hex::encode);
        let session = match &group_id {
            Some(g) if g.len() == 32 => storage.fetch_session_by_group_v1_id(g),
            Some(g) if g.len() == 64 => storage.fetch_session_by_group_v2_id(g),
            Some(g) => {
                tracing::warn!("Impossible group id {g} for typing message");
                return;
            }
            None => storage.fetch_session_by_recipient_id(recipient.id),
        };
        let Some(session) = session else {
            tracing::trace!(
                "No session for typing sender {:?} in {:?}",
                recipient.uuid,
                group_id.as_deref().unwrap_or("1:1"),
            );
            return;
        };

        let relations = vec![Relation::new(
            Subject::of::<whisperfish_store::schema::sessions::table>(),
            session.id,
        )];

        let svc_str = sender.service_id_string();
        match typing.action() {
            Action::Started => {
                let sent_at = typing
                    .timestamp
                    .map(|ts| {
                        DateTime::<Utc>::from_naive_utc_and_offset(millis_to_naive_chrono(ts), Utc)
                    })
                    .unwrap_or_else(Utc::now);
                tracing::info!("{svc_str} is typing");
                storage.observe_event(recipient.id, relations, TypingEvent::Started { sent_at });
            }
            Action::Stopped => {
                tracing::info!("{svc_str} stopped typing");
                storage.observe_event(recipient.id, relations, TypingEvent::Stopped);
            }
        }
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, ctx),
        fields(%metadata, %body),
    )]
    fn process_envelope(
        &mut self,
        Content { body, metadata }: Content,
        ctx: &mut <Self as Actor>::Context,
    ) {
        let storage = self.storage.clone().expect("storage initialized");
        let is_primary = self.config.get_device_id() == *DEFAULT_DEVICE_ID;

        match body {
            ContentBody::NullMessage(_message) => {
                tracing::trace!("Ignoring NullMessage");
            }
            ContentBody::DecryptionErrorMessage(message) => {
                tracing::error!(?message, "ignoring decryption error");
            }
            ContentBody::DataMessage(message) => {
                let is_valid = self.handle_message(
                    ctx,
                    None,
                    Some(metadata.sender),
                    &message,
                    None,
                    &metadata,
                    None,
                );
                if is_valid && metadata.needs_receipt {
                    self.handle_needs_delivery_receipt(ctx, &message, &metadata);
                }

                // XXX Maybe move this if test (and the one for edit) into handle_message?
                if !metadata.unidentified_sender {
                    self.handle_message_not_sealed(metadata.sender);
                }
            }
            ContentBody::EditMessage(edit) => {
                let message = edit
                    .data_message
                    .as_ref()
                    .expect("edit message contains data");
                let is_valid = self.handle_message(
                    ctx,
                    None,
                    Some(metadata.sender),
                    message,
                    None,
                    &metadata,
                    Some(millis_to_naive_chrono(
                        edit.target_sent_timestamp
                            .expect("edit message contains timestamp"),
                    )),
                );

                if is_valid && metadata.needs_receipt {
                    self.handle_needs_delivery_receipt(ctx, message, &metadata);
                }

                if !metadata.unidentified_sender {
                    self.handle_message_not_sealed(metadata.sender);
                }
            }
            // Destructure the message so we catch any changes
            ContentBody::SynchronizeMessage(message) => {
                // XXX process non-content sync message fields
                if !message.read.is_empty() {
                    tracing::trace!("SyncMessage read");

                    for read in &message.read {
                        // Signal uses timestamps in milliseconds, chrono has nanoseconds
                        // XXX: this should probably not be based on ts alone.
                        if let Some(timestamp) = read.timestamp.map(millis_to_naive_chrono) {
                            let Some(source_aci) = read.parse_sender_aci() else {
                                tracing::warn!("invalid sender ACI");
                                continue;
                            };
                            let source: Uuid = source_aci.into();
                            tracing::trace!(
                                "Message {timestamp} ({}) from {source} was read",
                                naive_chrono_rounded_down(timestamp),
                            );
                            if let Some(updated) = storage.mark_message_read(timestamp) {
                                self.inner
                                    .pinned()
                                    .borrow_mut()
                                    .messageReceipt(updated.session_id, updated.message_id)
                            }
                        }
                    }
                }
                if !message.viewed.is_empty() {
                    tracing::error!("SyncMessage viewed is not implemented");
                    tracing::debug!("{:?}", message.viewed);
                }
                if !message.sticker_pack_operation.is_empty() {
                    tracing::error!("SyncMessage sticker pack operation is not implemented");
                    tracing::debug!("{:?}", message.sticker_pack_operation);
                }
                let Some(content) = message.content else {
                    return;
                };
                match content {
                    SyncMessageContent::Sent(sent) => {
                        tracing::trace!("SyncMessage sent");
                        // These are messages sent through a paired device.
                        let address = sent.parse_destination_service_id();
                        if address.is_none() {
                            tracing::error!(
                                "Unparsable ServiceId: {:?}/{:?}",
                                sent.destination_service_id,
                                sent.destination_service_id_binary
                            );
                        }
                        let phonenumber = sent
                            .destination_e164
                            .as_deref()
                            .map(|s| phonenumber::parse(None, s))
                            .transpose()
                            .map_err(|_| {
                                tracing::error!(
                                    "Unparsable phonenumber: {}",
                                    sent.destination_e164()
                                )
                            })
                            .ok()
                            .flatten();

                        if let Some(message) = &sent.message {
                            self.handle_message(
                                ctx,
                                // Empty string mainly when groups,
                                // but maybe needs a check. TODO
                                phonenumber,
                                address,
                                message,
                                Some(sent.clone()),
                                &metadata,
                                None,
                            );
                        } else if let Some(edit) = &sent.edit_message {
                            let message = edit.data_message.as_ref().expect("edit message");
                            let edit = edit.target_sent_timestamp.expect("edit timestamp");

                            self.handle_message(
                                ctx,
                                // Empty string mainly when groups,
                                // but maybe needs a check. TODO
                                phonenumber,
                                address,
                                message,
                                Some(sent.clone()),
                                &metadata,
                                Some(millis_to_naive_chrono(edit)),
                            );
                        } else if let Some(story_message) = &sent.story_message {
                            tracing::error!("SyncMessage story message is not implemented (#580)");
                            tracing::trace!("{story_message:?}");
                        } else {
                            tracing::error!("SyncMessage sent with unhandled content: {sent:?}");
                        }
                    }
                    SyncMessageContent::Request(request) => {
                        tracing::trace!("SyncMessage request");
                        self.handle_sync_request(metadata, request);
                    }
                    SyncMessageContent::ViewOnceOpen(opened) => {
                        tracing::error!("SyncMessage view once open is not implemented");
                        tracing::debug!("{opened:?}");
                    }
                    SyncMessageContent::FetchLatest(fetch) => {
                        match fetch.r#type() {
                            LatestType::Unknown => {
                                tracing::error!("SyncMessage fetch latest unknown is unimplemented")
                            }
                            LatestType::LocalProfile => {
                                tracing::trace!("Scheduling local profile refresh");
                                ctx.notify(RefreshOwnProfile { force: true });
                            }
                            LatestType::StorageManifest => {
                                // XXX
                                tracing::error!(
                                    "SyncMessage fetch latest storage manifest is unimplemented"
                                )
                            }
                            LatestType::SubscriptionStatus => {
                                tracing::error!(
                                    "SyncMessage fetch latest subscription status is unimplemented"
                                )
                            }
                        }
                    }
                    SyncMessageContent::MessageRequestResponse(response) => {
                        self.handle_message_request_response(&response);
                    }
                    SyncMessageContent::Keys(keys) => {
                        tracing::debug!("Sync Keys message");
                        if !is_primary {
                            tracing::debug!("We're the primary device, ignore Keys sync response.");
                        } else if let Some(aep) = &keys.account_entropy_pool {
                            use std::str::FromStr;
                            match AccountEntropyPool::from_str(aep.as_str()) {
                                Ok(aep) => {
                                    storage.store_account_entropy_pool(&aep);
                                    let master_key =
                                        MasterKey::from_slice(aep.derive_svr_key().as_slice())
                                            .unwrap();
                                    storage.store_master_key(Some(&master_key));
                                    let storage_key =
                                        StorageServiceKey::from_master_key(&master_key);
                                    storage.store_storage_service_key(Some(&storage_key));
                                    // XXX Storage Service Manifest
                                }
                                Err(e) => {
                                    // XXX Send SyncMessage::Keys request later?
                                    tracing::error!("{:?}", e)
                                }
                            };
                        }
                    }
                    SyncMessageContent::Blocked(blocked) => {
                        tracing::debug!("Sync blocked message");
                        for e164 in blocked.numbers {
                            let Ok(e164) = PhoneNumber::from_str(&e164) else {
                                tracing::error!("Sync blocked: unparsable phone number: {e164}");
                                continue;
                            };
                            storage.mark_recipient_blocked_by_e164(&e164);
                        }
                        for aci in blocked.acis {
                            let Some(service_id) = ServiceId::parse_from_service_id_string(&aci)
                            else {
                                tracing::error!("Sync blocked: unparsable aci: {aci}");
                                continue;
                            };
                            storage.mark_recipient_blocked_by_address(&service_id);
                        }
                        if !blocked.group_ids.is_empty() {
                            tracing::error!("Blocking groups is not implemented");
                        }
                    }
                    SyncMessageContent::Contacts(contacts) => {
                        tracing::error!("SyncMessage contacts is not implemented");
                        tracing::debug!("{contacts:?}");
                    }
                    SyncMessageContent::Verified(verified) => {
                        tracing::error!("SyncMessage verified is not implemented");
                        tracing::debug!("{verified:?}");
                    }
                    SyncMessageContent::PniChangeNumber(pni_change_number) => {
                        tracing::error!("SyncMessage pni change number is not implemented");
                        tracing::debug!("{pni_change_number:?}");
                    }
                    SyncMessageContent::Configuration(conf) => {
                        let mut settings = SettingsBridge::default();
                        if let Some(value) = conf.read_receipts {
                            settings.set_enable_read_receipts(value);
                        }
                        if conf.unidentified_delivery_indicators.is_some() {
                            tracing::error!(
                                "Configuration: unidentified delivery indicator is not implemented"
                            );
                        }
                        if let Some(value) = conf.typing_indicators {
                            settings.set_enable_typing_indicators(value);
                        }
                        if let Some(value) = conf.read_receipts {
                            settings.set_enable_link_previews(value);
                        }
                    }
                    SyncMessageContent::OutgoingPayment(payment) => {
                        tracing::error!("SyncMessage outgoing payment is not implemented");
                        tracing::debug!("{payment:?}");
                    }
                    SyncMessageContent::DeleteForMe(delete) => {
                        tracing::error!("SyncMessage delete for me is not implemented");
                        tracing::debug!("{delete:?}");
                    }
                    SyncMessageContent::CallEvent(event) => {
                        tracing::error!("SyncMessage call event is not implemented");
                        tracing::debug!("{event:?}");
                    }
                    SyncMessageContent::CallLinkUpdate(update) => {
                        tracing::error!("SyncMessage call link update is not implemented");
                        tracing::debug!("{update:?}");
                    }
                    SyncMessageContent::CallLogEvent(event) => {
                        tracing::error!("SyncMessage call log event is not implemented");
                        tracing::debug!("{event:?}");
                    }
                    SyncMessageContent::AttachmentBackfillRequest(attachment_backfill_request) => {
                        tracing::error!(
                            "SyncMessage attachment backfill request is not implemented"
                        );
                        tracing::debug!("{attachment_backfill_request:?}");
                    }
                    SyncMessageContent::AttachmentBackfillResponse(
                        attachment_backfill_response,
                    ) => {
                        tracing::error!(
                            "SyncMessage attachment_backfill_response is not implemented"
                        );
                        tracing::debug!("{attachment_backfill_response:?}");
                    }
                    SyncMessageContent::DeviceNameChange(device_name_change) => {
                        tracing::error!("SyncMessage device name change is not implemented");
                        tracing::debug!("{device_name_change:?}");
                    }
                    SyncMessageContent::UsernameChange(_username_change) => {
                        tracing::error!("SyncMessage usernamename change is not implemented");
                        // UsernameChange is a nil-struct.
                        // Way to implement: fetch username + username entropy from storage. Or scan your own QR code, that should update it as well (but not the entropy).
                    }
                }
            }
            ContentBody::TypingMessage(typing) => {
                if self.settings.get_enable_typing_indicators() {
                    self.handle_typing_message(metadata.sender, &typing);
                } else {
                    tracing::debug!("Ignoring TypingMessage");
                }
            }
            ContentBody::ReceiptMessage(receipt) => {
                let receipt_type = receipt.r#type();
                let timestamps: Vec<NaiveDateTime> = receipt
                    .timestamp
                    .clone()
                    .into_iter()
                    .map(millis_to_naive_chrono)
                    .collect();
                let rcpt_timestamp =
                    millis_to_naive_chrono(metadata.client_timestamp.timestamp_millis() as u64);

                // Insert into cache first,
                // only remove if messages were matched.
                self.early_receipt_cache.add(metadata.clone(), receipt);
                match receipt_type {
                    ReceiptType::Delivery => {
                        tracing::debug!(
                            "{:?} received {} message(s) (delivery)",
                            metadata.sender.service_id_string(),
                            timestamps.len(),
                        );

                        let updated = storage.mark_messages_delivered(
                            metadata.sender,
                            timestamps,
                            rcpt_timestamp,
                        );

                        for updated in updated {
                            // Remove matched timestamps from cache
                            let _ = self
                                .early_receipt_cache
                                .take(naive_chrono_to_millis(updated.timestamp));

                            // Notify UI
                            self.inner
                                .pinned()
                                .borrow_mut()
                                .messageReceipt(updated.session_id, updated.message_id)
                        }
                    }
                    ReceiptType::Read => {
                        if self.settings.get_enable_read_receipts() {
                            tracing::debug!(
                                "{:?} read {} message(s)",
                                metadata.sender.service_id_string(),
                                timestamps.len(),
                            );

                            let updated = storage.mark_messages_read(
                                metadata.sender,
                                timestamps,
                                rcpt_timestamp,
                            );

                            for updated in updated {
                                // Remove matched timestamps from cache
                                self.early_receipt_cache
                                    .take(naive_chrono_to_millis(updated.timestamp));

                                // Notify UI
                                self.inner
                                    .pinned()
                                    .borrow_mut()
                                    .messageReceipt(updated.session_id, updated.message_id)
                            }
                        } else {
                            tracing::debug!("Ignoring DeliveryMessage(Read)");
                        }
                    }
                    ReceiptType::Viewed => {
                        tracing::warn!(
                            "Viewed receipts are not yet implemented. Please upvote issue #670"
                        );
                    }
                }
            }
            ContentBody::CallMessage(call) => {
                #[cfg(feature = "calling")]
                self.handle_call_message(ctx, metadata, call);

                #[cfg(not(feature = "calling"))]
                {
                    tracing::error!("Received CallMessage, but calling feature is not enabled.");
                    tracing::trace!("{call:?}");
                }
            }
            ContentBody::StoryMessage(story) => {
                tracing::error!("Received a Story, which is not yet implemented (#580)");
                tracing::trace!("{story:?}");
            }
        }
    }

    fn attachment_log(&self) -> std::fs::File {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.storage.as_ref().unwrap().path().join(format!(
                "attachments-{}.log",
                self.start_time.format("%Y-%m-%d_%H-%M")
            )))
            .expect("open attachment log")
    }

    fn cipher(&self, service_identity: ServiceIdKind) -> ServiceCipher<AciOrPniStorage> {
        let signal_server = self.signal_server();
        let server_config: ServiceConfiguration = signal_server.into();
        let device_id = self.config.get_device_id();
        let local_address = match service_identity {
            ServiceIdKind::Aci => self
                .self_aci
                .expect("aci when registered")
                .to_protocol_address(device_id),
            ServiceIdKind::Pni => self
                .self_pni
                .expect("pni set after whoami for ServiceCipher construction")
                .to_protocol_address(device_id),
        }
        .expect("valid device id");
        ServiceCipher::new(
            self.storage.as_ref().unwrap().aci_or_pni(service_identity),
            server_config.unidentified_sender_trust_roots,
            local_address,
        )
    }
}

impl Actor for ClientActor {
    type Context = actix::Context<Self>;

    fn started(&mut self, ctx: &mut Self::Context) {
        self.inner.pinned().borrow_mut().actor = Some(ctx.address());
        #[cfg(feature = "calling")]
        {
            self.call_state = Some(call::WhisperfishCallManager::new(ctx.address()));
            self.calls_model
                .pinned()
                .borrow_mut()
                .set_client(ctx.address());
        }
    }

    fn stopped(&mut self, ctx: &mut Self::Context) {
        self.inner.pinned().borrow_mut().actor = Some(ctx.address());

        self.inner.pinned().borrow_mut().connected = false;
        self.inner.pinned().borrow().connectedChanged();
    }
}

impl Handler<QueueMessage> for ClientActor {
    type Result = ();

    fn handle(&mut self, msg: QueueMessage, ctx: &mut Self::Context) -> Self::Result {
        let _span = tracing::trace_span!("QueueMessage", %msg).entered();
        let storage = self.storage.as_mut().unwrap();

        let session = storage
            .fetch_session_by_id(msg.session_id)
            .expect("existing session when sending");

        let quote = if msg.quote >= 0 {
            Some(
                storage
                    .fetch_message_by_id(msg.quote)
                    .expect("existing quote id"),
            )
        } else {
            None
        };

        let inserted_msg = storage.create_message(&crate::store::NewMessage {
            session_id: msg.session_id,
            source_addr: storage.fetch_self_service_address_aci(),
            text: msg.message,
            quote_timestamp: quote.map(|msg| naive_chrono_to_millis(msg.server_timestamp)),
            expires_in: session.expiring_message_timeout,
            expire_timer_version: session.expire_timer_version,
            ..crate::store::NewMessage::new_outgoing()
        });

        let mut resize_list = vec![];

        for attachment in &msg.attachments {
            let att_id = storage.insert_local_attachment(
                inserted_msg.id,
                Some(attachment.mime_type.as_str()),
                &attachment.path,
                &attachment.path,
                msg.is_voice_note,
            );
            let resizeable = attachment.mime_type.eq("image/jpeg")
                || attachment.mime_type.eq("image/png")
                || attachment.mime_type.eq("image/jpg");
            // XXX What about stickers? We must ignore them here.
            if resizeable {
                resize_list.push(att_id);
            }
        }

        if msg.is_voice_note {
            // If the attachment is a voice note, and we enabled automatic transcription,
            // trigger the transcription
            #[cfg(feature = "voice-note-transcription")]
            if self.settings.get_transcribe_voice_notes() {
                ctx.notify(voice_note_transcription::TranscribeVoiceNote {
                    message_id: inserted_msg.id,
                });
            }
        }

        if let Some(h) = self.message_expiry_notification_handle.as_ref() {
            h.send(()).expect("send message expiry notification");
        }

        if resize_list.is_empty() {
            tracing::debug!("Immediate SendMessage");
            ctx.notify(SendMessage(inserted_msg.id));
        } else {
            tracing::debug!("Delayed SendMessage");
            ctx.notify(resize_image::NewAttachmentResize {
                message_id: inserted_msg.id,
                attachment_ids: resize_list,
            });
        }
    }
}

#[derive(Debug, Message)]
#[rtype(result = "()")]
pub struct AttachmentsResized {
    message_id: i32,
    changed_data: Vec<(i32, String)>,
}

impl Handler<AttachmentsResized> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        AttachmentsResized {
            message_id,
            changed_data,
        }: AttachmentsResized,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        tracing::trace!("AttachmentsResized");
        let storage = self.storage.clone().unwrap();
        for (attachment_id, new_path) in changed_data.into_iter() {
            tracing::info!("Changing attachment {attachment_id} attachment_path to {new_path}");
            storage.update_attachment_path(attachment_id, new_path.as_str());
        }
        tracing::info!("Attachment resize completed, sending message {message_id}");
        ctx.notify(SendMessage(message_id));
    }
}

impl Handler<QueueExpiryUpdate> for ClientActor {
    type Result = ();

    fn handle(&mut self, msg: QueueExpiryUpdate, ctx: &mut Self::Context) -> Self::Result {
        let _span = tracing::trace_span!("QueueExpiryUpdate", %msg).entered();
        tracing::trace!(
            "Sending expiry of {:?} seconds to session {}",
            msg.expires_in,
            msg.session_id
        );
        let storage = self.storage.as_mut().unwrap();

        let mut session = storage
            .fetch_session_by_id(msg.session_id)
            .expect("existing session when sending");

        // TODO: #706
        if session.is_group() {
            tracing::error!(
                "Group change messages and group message expiry timer changes are not supported yet. Please upvote bugs #706 and #707"
            );
            return;
        }

        session.expire_timer_version = storage.update_expiration_timer(
            &session,
            msg.expires_in.map(|x| x.as_secs() as u32).or(Some(0)),
            None,
        );

        let msg = storage.create_message(&crate::store::NewMessage {
            session_id: session.id,
            source_addr: storage.fetch_self_service_address_aci(),
            expires_in: msg.expires_in,
            expire_timer_version: session.expire_timer_version,
            flags: DataMessageFlags::ExpirationTimerUpdate as i32,
            message_type: Some(MessageType::ExpirationTimerUpdate),
            ..crate::store::NewMessage::new_outgoing()
        });

        ctx.notify(SendMessage(msg.id));
    }
}

impl Handler<SendMessage> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    // Equiv of worker/send.go
    fn handle(&mut self, SendMessage(mid): SendMessage, ctx: &mut Self::Context) -> Self::Result {
        let _span = tracing::info_span!("ClientActor::SendMessage", message_id = mid).entered();
        let sender = self.message_sender();
        let storage = self.storage.as_mut().unwrap().clone();
        let msg = storage.fetch_augmented_message(mid, None).unwrap();
        let session = storage.fetch_session_by_id(msg.session_id).unwrap();
        let session_id = session.id;

        if msg.sent_timestamp.is_some() {
            tracing::warn!("Message already sent, refusing to retransmit.");
            return Box::pin(async {}.into_actor(self).map(|_, _, _| ()));
        }

        tracing::trace!("Sending for session: {}", session);
        tracing::trace!("Sending message: {}", msg.inner);

        let addr = ctx.address();
        // XXX What about PNI? When should we use it?
        let self_addr = self.self_aci.unwrap();
        Box::pin(
            async move {
                let mut sender = sender.await?;
                if let SessionType::GroupV1(_group) = &session.r#type {
                    // FIXME
                    tracing::error!("Cannot send to Group V1 anymore.");
                }
                let group_v2 = session.group_context_v2();
                if session.is_group_v2() {
                    let gv2 = session.unwrap_group_v2();
                    let Some(self_member) = storage.fetch_group_v2_self_member(&gv2.id) else {
                        return Err(anyhow!("Not member of the group '{}', will not send message", gv2.name));
                    };
                    if gv2.announcement_only && self_member.role < (Role::Administrator as i32) {
                        return Err(anyhow!("Only administrators can send messages in group '{}'", gv2.name));
                    }
                }

                let timestamp = naive_chrono_to_millis(msg.server_timestamp);

                let quote = msg
                    .quote_id
                    .and_then(|quote_id| storage.fetch_augmented_message(quote_id, Some(session_id)))
                    .map(|quoted_message| {
                        if !quoted_message.attachments > 0 {
                            tracing::warn!("Quoting attachments is incomplete.  Here be dragons.");
                        }
                        let quote_sender = quoted_message
                            .sender_recipient_id
                            .and_then(|x| storage.fetch_recipient_by_id(x))
                            .and_then(|r| r.uuid);

                        Quote {
                            id: Some(naive_chrono_to_millis(quoted_message.server_timestamp)),
                            author_aci: quote_sender.as_ref().map(Uuid::to_string),
                            author_aci_binary: quote_sender.as_ref().map(Uuid::as_bytes).map(Vec::from),
                            text: quoted_message.text.clone(),

                            ..Default::default()
                        }
                    });

                let mut content = DataMessage {
                    // Don't send body in "contol messages"
                    body: match msg.flags {
                        0 => msg.text.clone(),
                        _ => None,
                    },
                    flags: if msg.flags != 0 {
                        Some(msg.flags as _)
                    } else {
                        None
                    },
                    timestamp: Some(timestamp),
                    // XXX: depends on the features in the message!
                    required_protocol_version: Some(0),
                    group_v2,

                    profile_key: storage.fetch_self_recipient_profile_key(),
                    quote,
                    expire_timer: if msg.expire_timer_version > 0 {
                        msg.expires_in.map(|x| x as u32).or(Some(0))
                    } else {
                        msg.expires_in.map(|x| x as u32)
                    },
                    expire_timer_version: Some(msg.expire_timer_version as u32),
                    body_ranges: crate::store::body_ranges::to_vec(msg.message_ranges.as_ref()),
                    ..Default::default()
                };

                let attachments = storage.fetch_attachments_for_message(msg.id);

                for mut attachment in attachments {
                    let attachment_path = attachment
                        .absolute_attachment_path()
                        .expect("attachment path when uploading");
                    let contents =
                        tokio::fs::read(attachment_path.as_ref())
                            .await
                            .context("reading attachment")?;

                    let content_type = match mime_guess::from_path(attachment_path.as_ref()).first() {
                        Some(mime) => mime.essence_str().into(),
                        None => String::from("application/octet-stream"),
                    };

                    let file_name = attachment.file_name.as_ref()
                        .or(attachment.attachment_path.as_ref())
                        .map(Path::new)
                        .unwrap()
                        .file_name()
                        .map(|f| f.to_string_lossy().into_owned());

                    if attachment.visual_hash.is_none() && content_type.starts_with("image/") {
                        tracing::debug!("Computing blurhash for attachment {}", attachment.id);
                        match image::load_from_memory(&contents) {
                            Ok(img) => {
                                let (width, height) = img.dimensions();
                                let img = img.to_rgba8();
                                let hash = tokio::task::spawn_blocking(move || {
                                    blurhash::encode(4, 3, width, height, &img).expect("blurhash encodable image")
                                })
                                .await
                                .context("computing blurhash")?;
                                storage.store_attachment_visual_hash(attachment.id, &hash, width, height);
                                attachment.visual_hash = Some(hash);
                                attachment.width = Some(width as i32);
                                attachment.height = Some(height as i32);
                            }
                            Err(e) => {
                                tracing::warn!("Could not load image for blurhash: {}", e);
                            }
                        }
                    }

                    let spec = AttachmentSpec {
                        content_type,
                        length: contents.len(),
                        file_name,
                        preview: None,
                        voice_note: Some(attachment.is_voice_note),
                        borderless: Some(attachment.is_borderless),
                        width: attachment.width.map(|x| x as u32),
                        height: attachment.height.map(|x| x as u32),
                        caption: attachment.caption,
                        blur_hash: attachment.visual_hash,
                    };
                    let ptr = match sender.upload_attachment(spec, contents, &mut rand::rng()).await {
                        Ok(v) => v,
                        Err(e) => {
                            anyhow::bail!("Failed to upload attachment: {}", e);
                        }
                    };
                    storage.store_attachment_pointer(attachment.id, &ptr);
                    content.attachments.push(ptr);
                }

                let res = addr
                    .send(DeliverMessage {
                        content,
                        online: false,
                        timestamp,
                        destination: session.r#type.into(),
                        for_story: false,
                    })
                    .await?;

                match res {
                    Ok(results) => {
                        let unidentified = results.iter().all(|res| match res {
                            // XXX: We should be able to send unidentified messages to our own devices too.
                            Ok(message) => message.unidentified || (message.recipient == self_addr),
                            _ => false,
                        });

                        // Look for Ok recipients that couldn't deliver on unidentified.
                        for result in results.iter().filter_map(|res| res.as_ref().ok()) {
                            // Look up recipient to check the current state
                            let recipient = storage
                                .fetch_recipient(&result.recipient)
                                .expect("sent recipient in db");
                            let target_state = if result.unidentified {
                                // Unrestricted and success; keep unrestricted
                                if recipient.unidentified_access_mode
                                    == UnidentifiedAccessMode::Unrestricted
                                {
                                    UnidentifiedAccessMode::Unrestricted
                                } else {
                                    // Success; set Enabled
                                    UnidentifiedAccessMode::Enabled
                                }
                            } else {
                                // Failure; set Disabled
                                UnidentifiedAccessMode::Disabled
                            };
                            if recipient.profile_key().is_some()
                                && recipient.unidentified_access_mode != target_state
                            {
                                // Recipient with profile key, but could not send unidentified.
                                // Mark as disabled.
                                tracing::debug!(
                                    "Setting unidentified access mode for {:?} from {:?} to {:?}",
                                    recipient.uuid.unwrap(),
                                    recipient.unidentified_access_mode,
                                    target_state
                                );
                                storage.set_recipient_unidentified(&recipient, target_state);
                            }
                        }

                        let successes = results.iter().filter(|res| res.is_ok()).count();
                        let all_ok = successes == results.len();
                        if all_ok {
                            storage.dequeue_message(mid, chrono::Utc::now().naive_utc(), unidentified);

                            Ok((session_id, mid, msg.inner.text))
                        } else {
                            storage.fail_message(mid);
                            let result_count = results.len();
                            for error in results.into_iter().filter_map(Result::err) {
                                tracing::error!("Could not deliver message: {}", error);
                                match error {
                                    MessageSenderError::ProofRequired { token, options } => {
                                        // Note: 'recaptcha' can refer to reCAPTCHA or hCaptcha
                                        let recaptcha = String::from("recaptcha");

                                        if options.contains(&recaptcha) {
                                            addr.send(ProofRequired {
                                                token: token.to_owned(),
                                                kind: recaptcha,
                                            })
                                            .await
                                            .expect("deliver captcha required");
                                        } else {
                                            tracing::warn!("Rate limit proof requested, but type 'recaptcha' wasn't available!");
                                        }
                                    },
                                    MessageSenderError::NotFound { service_id } => {
                                        tracing::warn!("Recipient not found, removing device sessions {:?}", service_id);
                                        // XXX: This is a hack; we always have an ACI here for now.
                                        let num = match ServiceId::from(self_addr).kind() {
                                            ServiceIdKind::Aci =>
                                                storage.aci_storage().delete_all_sessions(&service_id).await?,
                                            ServiceIdKind::Pni =>
                                                storage.pni_storage().delete_all_sessions(&service_id).await?,
                                        };

                                        tracing::trace!("Removed {} device session(s)", num);
                                    },
                                    _ => {
                                        tracing::error!("The above error goes unhandled.");
                                    }
                                };
                            }
                            tracing::error!("Successfully delivered message to {} out of {} recipients", successes, result_count);
                            anyhow::bail!("Could not deliver message.")
                        }
                    }
                    Err(e) => {
                        storage.fail_message(mid);
                        Err(e)
                    }
                }
            }.instrument(tracing::debug_span!("sending message", mid))
            .into_actor(self)
            .map(move |res, act, _ctx| {
                match res {
                    Ok((sid, mid, message)) => {
                        act.inner.pinned().borrow().messageSent(
                            sid,
                            mid,
                            message.unwrap_or_default().into(),
                        );
                    }
                    Err(e) => {
                        tracing::error!("Sending message: {}", e);
                        // Persist the failed state, so the message does not stay
                        // queued forever (e.g. on attachment upload failures).
                        act.storage.as_ref().unwrap().fail_message(mid);
                        act.inner.pinned().borrow().messageNotSent(session_id, mid);
                        if let Some(MessageSenderError::NotFound { .. }) = e.downcast_ref() {
                            // Handles session-is-not-a-group ok
                            act.inner
                                .pinned()
                                .borrow()
                                .refresh_group_v2(session_id as _);
                        }
                    }
                };
            }),
        )
    }
}

impl Handler<ResetSession> for ClientActor {
    type Result = ();

    fn handle(&mut self, command: ResetSession, ctx: &mut Self::Context) -> Self::Result {
        let mut storage = self.storage.clone().unwrap();
        let addr = ctx.address();

        actix::spawn(async move {
            let (recipient, service_ids) = match command {
                ResetSession::Device(address) => {
                    // 1. Delete all direct sessions with this ProtocolAddress
                    let aci = storage.aci_storage().delete_session(&address).await;
                    let pni = storage.pni_storage().delete_session(&address).await;
                    if aci.is_err() && pni.is_err() {
                        tracing::warn!("did not remove any direct sessions");
                        // Continue, maybe send NullMessage
                    }
                    let service_id = ServiceId::parse_from_service_id_string(address.name())
                        .expect("valid protocol address");

                    // Fetch the recipient to check last session reset time
                    let Some(recipient) = storage.fetch_recipient(&service_id) else {
                        tracing::warn!(
                            ?service_id,
                            "recipient not found in database, skipping NullMessage"
                        );
                        return Ok(());
                    };

                    (recipient, vec![service_id])
                }
                ResetSession::Session(service_id) => {
                    // 1. Delete all direct sessions with this ServiceId
                    let aci = storage.aci_storage().delete_all_sessions(&service_id).await;
                    let pni = storage.pni_storage().delete_all_sessions(&service_id).await;
                    if aci.unwrap_or(0) + pni.unwrap_or(0) == 0 {
                        tracing::warn!("did not remove any direct sessions");
                        // Continue, maybe send NullMessage
                    }

                    // Fetch the recipient to check last session reset time
                    let Some(recipient) = storage.fetch_recipient(&service_id) else {
                        tracing::warn!(
                            ?service_id,
                            "recipient not found in database, skipping NullMessage"
                        );
                        return Ok(());
                    };

                    (recipient, vec![service_id])
                }
                ResetSession::Recipient(recipient_id) => {
                    let Some(recipient) = storage.fetch_recipient_by_id(recipient_id) else {
                        tracing::warn!("no recipient with id {recipient_id}");
                        return Ok(());
                    };

                    let aci = recipient.uuid.map(Into::into).map(ServiceId::Aci);
                    let pni = recipient.pni.map(Into::into).map(ServiceId::Pni);
                    let service_ids = aci.into_iter().chain(pni).collect::<Vec<_>>();

                    let mut count = 0;
                    // 1. Delete all direct sessions with these ServiceIds
                    for service_id in &service_ids {
                        let aci = storage.aci_storage().delete_all_sessions(service_id).await;
                        let pni = storage.pni_storage().delete_all_sessions(service_id).await;
                        count += aci.unwrap_or(0);
                        count += pni.unwrap_or(0);
                    }

                    if count == 0 {
                        tracing::warn!("did not remove any direct sessions");
                        // Continue, maybe send NullMessage
                    }
                    (recipient, service_ids)
                }
            };

            // 2. Remove our own sender keys for the contact
            // storage.aci_storage().delete_all_sender_keys_for()

            // 3. Send a NullMessage with rate limiting
            // Check rate limiting
            let now = Utc::now();
            let time_since_last_reset = recipient
                .last_session_reset
                .map(|last_reset| now.signed_duration_since(last_reset.and_utc()));

            if let Some(duration_since_reset) = time_since_last_reset {
                if duration_since_reset < SESSION_RESET_INTERVAL {
                    tracing::warn!(
                        %duration_since_reset,
                        "Skipping NullMessage.",
                    );
                    return Ok(());
                }

                tracing::info!(
                    "We're good! Sending a null message. Time since last reset: {:?}",
                    duration_since_reset
                );
            } else {
                tracing::info!("No previous session reset found. Sending null message.");
            }

            for service_id in service_ids {
                // Send NullMessage
                for res in addr
                    .send(DeliverMessage {
                        content: NullMessage::generate(&mut rand::rng()),
                        online: false,
                        timestamp: now.timestamp_millis() as u64,
                        destination: DeliveryRecipient::ServiceId(service_id),
                        for_story: false,
                    })
                    .await??
                {
                    if let Err(e) = res {
                        tracing::error!(error=%e, "error sending NullMessage");
                    }
                }
            }

            // Update last session reset time
            storage.update_last_session_reset(recipient.id, now.naive_utc());
            tracing::info!(%now, "saved last reset time");

            Ok::<(), anyhow::Error>(())
        });
    }
}

impl Handler<SendTypingNotification> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(
        &mut self,
        SendTypingNotification {
            session_id,
            is_start,
        }: SendTypingNotification,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        tracing::debug!(
            "ClientActor::SendTypingNotification({}, {})",
            session_id,
            is_start
        );
        let storage = self.storage.as_mut().unwrap();
        let addr = ctx.address();

        let session = storage.fetch_session_by_id(session_id).unwrap();
        assert_eq!(session_id, session.id);

        tracing::trace!("Sending typing notification for session: {}", session);

        // Since we don't want to stress database needlessly,
        // cache the sent TypingMessage timestamps and try to
        // match delivery receipts against it when they arrive.

        self.clear_transient_timstamps();
        let now = Utc::now().timestamp_millis() as u64;
        self.transient_timestamps.insert(now);

        Box::pin(
            async move {
                // Mirrors Android's TypingSendJob: refuse typing indicators to
                // terminated groups.
                if let SessionType::GroupV2(group) = &session.r#type
                    && group.terminated
                {
                    tracing::warn!(
                        "Refusing typing notification to terminated group {} \
                         (session {})",
                        group.id,
                        session.id
                    );
                    return Ok::<_, anyhow::Error>(session_id);
                }

                let group_id = match &session.r#type {
                    SessionType::DirectMessage(_) => None,
                    SessionType::GroupV1(group) => {
                        Some(hex::decode(&group.id).expect("valid hex identifiers in db"))
                    }
                    SessionType::GroupV2(group) => {
                        Some(hex::decode(&group.id).expect("valid hex identifiers in db"))
                    }
                };

                let content = TypingMessage {
                    timestamp: Some(now),
                    action: Some(if is_start {
                        Action::Started
                    } else {
                        Action::Stopped
                    } as _),
                    group_id,
                };

                addr.send(DeliverMessage {
                    content,
                    online: true,
                    timestamp: now,
                    destination: session.r#type.into(),
                    for_story: false,
                })
                .await?
                .map(|results| {
                    let mut failures = 0;
                    for result in &results {
                        if let Err(e) = result {
                            failures += 1;
                            tracing::trace!(%e, "typing notification not delivered");
                        }
                    }
                    if failures > 0 {
                        tracing::debug!(
                            failures,
                            session_id,
                            "typing notification not delivered to all devices"
                        );
                    }
                })?;

                // DeliverMessage collects per-device results; surface failures
                // instead of pretending the whole fan-out succeeded.

                Ok::<_, anyhow::Error>(session_id)
            }
            .into_actor(self)
            .map(move |res, _act, _ctx| {
                match res {
                    Ok(sid) => {
                        tracing::trace!(
                            "Successfully sent typing notification for session {}",
                            sid
                        );
                    }
                    Err(e) => {
                        tracing::error!("Delivering typing notification: {}", e);
                    }
                };
            }),
        )
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct SendReaction {
    pub message_id: i32,
    pub sender_id: i32,
    pub emoji: String,
    pub remove: bool,
}

impl Handler<SendReaction> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(
        &mut self,
        SendReaction {
            message_id,
            sender_id,
            emoji,
            remove,
        }: SendReaction,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        tracing::debug!(
            "ClientActor::SendReaction({}, {}, {}, {:?})",
            message_id,
            sender_id,
            emoji,
            remove
        );

        let storage = self.storage.as_mut().unwrap();
        let own_id = storage.fetch_self_recipient_id();
        let message = storage.fetch_message_by_id(message_id).unwrap();

        // Outgoing messages should not have sender_recipient_id set
        let (sender_id, emoji) = if sender_id > 0 && sender_id != own_id {
            (sender_id, emoji)
        } else {
            if !message.is_outbound {
                panic!("Inbound message {} has no sender recipient ID", message_id);
            }
            if remove {
                let reaction = storage.fetch_reaction(message_id, own_id);
                if let Some(r) = reaction {
                    (own_id, r.emoji)
                } else {
                    // XXX: Don't continue - we should remove the same emoji
                    tracing::error!("Message {} doesn't have our own reaction!", message_id);
                    (own_id, emoji)
                }
            } else {
                (own_id, emoji)
            }
        };

        let session = storage.fetch_session_by_id(message.session_id).unwrap();
        let sender_recipient = storage.fetch_recipient_by_id(sender_id).unwrap();
        assert_eq!(
            sender_id, sender_recipient.id,
            "message sender recipient id mismatch"
        );

        // Mirrors Android's ReactionSendJob: refuse reactions to terminated groups.
        if let SessionType::GroupV2(group) = &session.r#type
            && group.terminated
        {
            tracing::warn!(
                "Refusing reaction to terminated group {} (session {})",
                group.id,
                session.id
            );
            return Box::pin(async {}.into_actor(self).map(|_, _, _| ()));
        }

        self.clear_transient_timstamps();
        let now = Utc::now();
        self.transient_timestamps
            .insert(now.timestamp_millis() as u64);

        let addr = ctx.address();
        Box::pin(
            async move {
                let group_v2 = session.group_context_v2();

                let expire_timer = if session.is_group() {
                    None
                } else {
                    session.expiring_message_timeout.map(|t| t.as_secs() as _)
                };
                let expire_timer_version = if session.is_group() {
                    None
                } else {
                    Some(session.expire_timer_version as _)
                };

                let content = DataMessage {
                    group_v2,
                    timestamp: Some(now.timestamp_millis() as u64),
                    required_protocol_version: Some(4), // Source: received emoji from Signal Android
                    expire_timer,
                    expire_timer_version,
                    reaction: Some(Reaction {
                        emoji: Some(emoji.clone()),
                        remove: Some(remove),
                        target_author_aci: sender_recipient.uuid.map(|u| u.to_string()),
                        target_author_aci_binary: sender_recipient
                            .uuid
                            .map(|u| u.as_bytes().to_vec()),
                        target_sent_timestamp: Some(naive_chrono_to_millis(
                            message.server_timestamp,
                        )),
                    }),
                    ..Default::default()
                };

                addr.send(DeliverMessage {
                    content,
                    online: false,
                    timestamp: now.timestamp_millis() as u64,
                    destination: session.r#type.into(),
                    for_story: false,
                })
                .await?
                .map(|_| (emoji, now, own_id))
            }
            .into_actor(self)
            .map(move |res, _act, ctx| {
                match res {
                    Ok((emoji, timestamp, sender_id)) => {
                        ctx.notify(ReactionSent {
                            message_id,
                            sender_id,
                            remove,
                            emoji,
                            timestamp: timestamp.naive_utc(),
                        });
                        tracing::trace!("Reaction sent to message {}", message_id);
                    }
                    Err(e) => {
                        tracing::error!("Could not sent Reaction: {}", e);
                    }
                };
            }),
        )
    }
}

impl Handler<ReactionSent> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        ReactionSent {
            message_id,
            sender_id,
            remove,
            emoji,
            timestamp,
        }: ReactionSent,
        _ctx: &mut Self::Context,
    ) {
        let storage = self.storage.as_mut().unwrap();
        if remove {
            let _ = storage.remove_reaction(message_id, sender_id);
        } else {
            let _ = storage.save_reaction(message_id, sender_id, emoji, timestamp);
        }
    }
}

impl<T: Into<ContentBody>> Handler<DeliverMessage<T>> for ClientActor {
    type Result = ResponseFuture<Result<Vec<SendMessageResult>, anyhow::Error>>;

    fn handle(&mut self, msg: DeliverMessage<T>, _ctx: &mut Self::Context) -> Self::Result {
        let DeliverMessage {
            content,
            timestamp,
            online,
            destination: session,
            for_story,
        } = msg;
        let content = content.into();

        tracing::trace!("Transmitting {:?} with timestamp {}", content, timestamp);

        let storage = self.storage.clone().unwrap();
        let sender = self.message_sender();
        // XXX What about PNI? When should we use it?
        let local_addr = self.self_aci.unwrap();
        let cert_type = if self.settings.get_share_phone_number() {
            CertType::UuidOnly
        } else {
            CertType::Complete
        };

        let certs = self.unidentified_certificates.clone();

        Box::pin(async move {
            let mut sender = sender.await?;

            let results = match &session {
                DeliveryRecipient::Session(SessionType::GroupV1(_group)) => {
                    // FIXME
                    tracing::error!("Cannot send to Group V1 anymore.");
                    Vec::new()
                }
                DeliveryRecipient::Session(SessionType::GroupV2(group)) => {
                    let members = storage.fetch_group_members_by_group_v2_id(&group.id);
                    let members = members
                        .iter()
                        .filter_map(|(_member, recipient)| {
                            let member = recipient.to_service_address();

                            if !recipient.is_registered
                                || Some(ServiceId::from(local_addr)) == member
                            {
                                None
                            } else if let Some(member) = member {
                                // XXX change the cert type when we want to introduce E164 privacy.
                                let access = certs.access_for(cert_type, recipient, for_story);
                                Some((member, access, recipient.needs_pni_signature))
                            } else {
                                tracing::warn!(
                                    "No known UUID for {}; will not deliver this message.",
                                    recipient.e164_or_address()
                                );
                                None
                            }
                        })
                        .collect::<Vec<_>>();
                    // Clone + async closure means we can use an immutable borrow.
                    let results = sender
                        .send_message_to_group(&members, content, timestamp, online)
                        .await;

                    // `send_message_to_group` returns one result per member, in
                    // `members` order. For every member we carried a PNI signature
                    // for and that sent successfully, clear the flag again so we do
                    // not re-attach the signature (and re-assert the PNI↔ACI link)
                    // on every subsequent outbound send. Unlike Signal Android, we
                    // clear on the first send rather than on delivery-receipt
                    // acknowledgement of every device (signal-android
                    // PendingPniSignatureMessageTable).
                    for ((member, _, needs_pni_signature), result) in
                        members.iter().zip(results.iter())
                    {
                        if *needs_pni_signature
                            && result.is_ok()
                            && let Some(recipient) = storage.fetch_recipient(member)
                        {
                            storage.mark_recipient_needs_pni_signature(&recipient, false);
                        }
                    }

                    results
                }
                DeliveryRecipient::Session(SessionType::DirectMessage(recipient)) => {
                    let svc = recipient.to_service_address();

                    let access = certs.access_for(cert_type, recipient, for_story);

                    if let Some(svc) = svc {
                        if !recipient.is_registered {
                            anyhow::bail!("Unregistered recipient {}", svc.service_id_string());
                        }

                        // XXX: upstream Signal requests explicit permission (blocking the
                        //      UI until the identity reset is acknowledged) for a reset event.
                        //      We accept the reset and trigger a message in the session.
                        let result =
                            retofu::maybe_reset_identity(&storage, ServiceIdKind::Aci, || {
                                let mut sender = sender.clone();
                                let content = content.clone();
                                let access = access.as_ref();
                                async move {
                                    sender
                                        .send_message(
                                            &svc,
                                            access,
                                            content,
                                            timestamp,
                                            recipient.needs_pni_signature,
                                            online,
                                        )
                                        .await
                                }
                            })
                            .await;

                        // If we just carried a PNI signature to this recipient and
                        // the send succeeded, clear the flag so we do not re-attach
                        // the signature (and re-assert the PNI<->ACI link) on every
                        // subsequent outbound send. See the group path for a note on
                        // this shortcut over Signal Android.
                        if recipient.needs_pni_signature && result.is_ok() {
                            storage.mark_recipient_needs_pni_signature(recipient, false);
                        }

                        vec![result]
                    } else {
                        anyhow::bail!("Recipient id {} has no UUID", recipient.id);
                    }
                }

                DeliveryRecipient::ServiceId(svc) => {
                    vec![
                        sender
                            .send_message(
                                svc,
                                // XXX: This always sends identified. We could make an attempt to work back to the
                                // recipient, to maybe find that we can use sealed sending.
                                None, content, timestamp,
                                // Same with the PNI signature; we're directly targetting a
                                // ServiceId, so we might not have that info.
                                false, online,
                            )
                            .await,
                    ]
                }
            };
            Ok(results)
        })
    }
}

impl Handler<DeliverSyncMessage> for ClientActor {
    type Result = ResponseFuture<Result<(), MessageSenderError>>;

    fn handle(&mut self, sync: DeliverSyncMessage, ctx: &mut Self::Context) -> Self::Result {
        let sync = sync.0;
        let sender = self.message_sender();
        let client = ctx.address();

        Box::pin(async move {
            let mut sender = match sender.await {
                Ok(sender) => sender,
                Err(error) => {
                    let Some(time) = error
                        .can_retry()
                        .retry_delay_or(chrono::Duration::seconds(30))
                    else {
                        tracing::error!(%error, "message sender encountered an error");
                        return Err(error.into());
                    };

                    tracing::warn!(%error, "message sender encountered an error, retrying in {time}");
                    tokio::time::sleep(time.to_std().expect("timedelta within bounds")).await;
                    let _ = client.send(DeliverSyncMessage(sync)).await;
                    return Err(error.into());
                }
            };
            sender.send_sync_message(sync).await
        })
    }
}

impl Handler<StorageReady> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        StorageReady { storage }: StorageReady,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        self.storage = Some(storage.clone());
        let e164 = self
            .config
            .get_tel()
            .expect("phonenumber present after any registration");
        let aci = self.config.get_aci();
        // XXX What if WhoAmI has not yet run?
        let pni = self.config.get_pni();
        let device_id = self.config.get_device_id();

        tracing::info!("E.164: {e164}, ACI: {aci:?}, PNI: {pni:?}, DeviceId: {device_id}");

        self.self_aci = aci.map(Aci::from);
        self.self_pni = pni.map(Pni::from);

        storage.mark_pending_messages_failed();

        #[cfg(feature = "calling")]
        {
            // Calls that were ringing when the application stopped
            // cannot be in progress anymore.
            let stale = storage.conclude_stale_calls();
            if stale > 0 {
                tracing::info!("Concluded {stale} call(s) that were ringing at shutdown");
            }
        }

        let credentials = ServiceCredentials {
            aci,
            pni,
            phonenumber: E164::from_str(&e164.to_string()).unwrap(), // TODO: E164 cleanup
            password: Some(storage.signal_password().unwrap()),
            device_id: Some(device_id),
        };

        let _span = tracing::trace_span!("whisperfish startup").entered();

        self.self_aci = credentials.aci.map(Aci::from);
        self.self_pni = credentials.pni.map(Pni::from);
        self.credentials = Some(credentials);

        self.queue_migrations(ctx);

        ctx.notify(Restart);
        // XXX Restart now calls RefreshPreKeys. This could be wrong.
        // ctx.notify(RefreshPreKeys);
    }
}

#[derive(Message)]
#[rtype(result = "()")]
struct Restart;

impl Handler<Restart> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(&mut self, _: Restart, ctx: &mut Self::Context) -> Self::Result {
        let service = self.authenticated_service();
        let credentials = self.credentials.clone().unwrap();
        let connectable = self.migration_state.connectable();

        if self.message_expiry_notification_handle.is_none() {
            let (message_expiry_notification_handle, message_expiry_notification) =
                tokio::sync::mpsc::unbounded_channel();
            ctx.add_stream(ExpiredMessagesStream::new(
                self.storage.clone().unwrap(),
                message_expiry_notification,
            ));
            self.message_expiry_notification_handle = Some(message_expiry_notification_handle);
        }

        if let Some(handle) = self.message_stream_handle.take() {
            ctx.cancel_future(handle);
        }

        let profile_updater = self.profile_updater();

        self.inner.pinned().borrow_mut().connected = false;
        self.inner.pinned().borrow().connectedChanged();
        Box::pin(
            async move {
                connectable.await;
                let mut receiver = MessageReceiver::new(service.clone());

                let pipe = receiver.create_message_pipe(credentials, false).await?;
                let i_ws = pipe.ws();
                let ws = std::sync::Arc::new(i_ws);

                // Notify workers for reconnection
                profile_updater
                    .send(Reconnected {
                        ws: std::sync::Arc::downgrade(&ws),
                    })
                    .await?;

                anyhow::Result::<_>::Ok((pipe, ws))
            }
            .instrument(tracing::trace_span!("set up message receiver"))
            .into_actor(self)
            .map(move |pipe, act, ctx| match pipe {
                Ok((pipe, ws)) => {
                    tracing::info!("message stream established");
                    // Store the identified websocket for reuse
                    act.identified_websocket.send_replace(Some(ws.clone()));
                    ctx.notify_later(RefreshPreKeys, Duration::from_secs(2));

                    // XXX Maybe RefreshPreKeys should call this or something?
                    ctx.notify_later(
                        unidentified::RotateUnidentifiedCertificates,
                        Duration::from_secs(10),
                    );
                    act.message_stream_handle = Some(
                        ctx.add_stream(
                            pipe.stream()
                                .instrument(tracing::info_span!("message receiver")),
                        ),
                    );

                    act.inner.pinned().borrow_mut().queueEmpty = false;
                    act.initial_queue_process_state = QueueProcessState::Starting;
                    act.inner.pinned().borrow().queueEmptyChanged();

                    ctx.set_mailbox_capacity(1);
                    act.inner.pinned().borrow_mut().connected = true;
                    act.inner.pinned().borrow().connectedChanged();
                }
                Err(e) => {
                    let delay = Duration::from_secs(10);
                    tracing::error!(error = %e, "Error starting stream. Retrying in {delay:?}");
                    ctx.notify_later(Restart, delay);
                }
            }),
        )
    }
}

/// Queue a force-refresh of a profile fetch
#[derive(Message, Debug)]
#[rtype(result = "()")]
pub enum RefreshProfile {
    BySession(i32),
    ByRecipientId(i32),
}

impl Handler<RefreshProfile> for ClientActor {
    type Result = ();

    fn handle(&mut self, profile: RefreshProfile, _ctx: &mut Self::Context) {
        let _span = tracing::trace_span!("ClientActor::RefreshProfile({:?})", ?profile).entered();
        let storage = self.storage.as_ref().unwrap();
        let recipient = match profile {
            RefreshProfile::BySession(session_id) => {
                match storage.fetch_session_by_id(session_id).map(|x| x.r#type) {
                    Some(SessionType::DirectMessage(recipient)) => recipient,
                    None => {
                        tracing::error!("No session with id {}", session_id);
                        return;
                    }
                    _ => {
                        tracing::error!("Can only refresh profiles for DirectMessage sessions.");
                        return;
                    }
                }
            }
            RefreshProfile::ByRecipientId(id) => match storage.fetch_recipient_by_id(id) {
                Some(r) => r,
                None => {
                    tracing::error!("No recipient with id {}", id);
                    return;
                }
            },
        };
        storage.mark_profile_outdated(&recipient);
        self.profile_updater()
            .try_send(super::profile_refresh::WakeUp)
            .ok();
    }
}

impl StreamHandler<Result<Incoming, ServiceError>> for ClientActor {
    fn handle(&mut self, msg: Result<Incoming, ServiceError>, ctx: &mut Self::Context) {
        let (guid, msg, ack) = match msg {
            Ok(Incoming::Envelope { envelope, ack }) => {
                let guid = envelope.parse_server_guid().expect("server guid set");
                (guid, envelope, ack)
            }
            Ok(Incoming::QueueEmpty) => {
                tracing::debug!("Message queue is empty!");
                self.initial_queue_process_state.observe_signal();
                let inner = self.inner.pinned();
                let mut inner = inner.borrow_mut();
                if self.initial_queue_process_state.is_done() && !inner.queueEmpty {
                    inner.queueEmpty = true;
                    inner.queueEmptyChanged();
                }
                return;
            }
            Err(e) => {
                // XXX: we might want to dispatch on this error.
                tracing::error!("MessagePipe pushed an error: {:?}", e);
                return;
            }
        };

        let Some(incoming_address) = msg.parse_destination_service_id() else {
            tracing::warn!("Message has no destination service id; ignoring");
            return;
        };
        if ![
            self.self_aci.map(ServiceId::from),
            self.self_pni.map(ServiceId::from),
        ]
        .iter()
        .any(|self_dest| self_dest == &Some(incoming_address))
        {
            tracing::warn!(
                "Message destination {:?} doesn't match our ACI or PNI. Dropping.",
                incoming_address
            );
            return;
        }

        let sender_address = msg
            .parse_source_service_id()
            .zip(msg.source_device_id)
            .and_then(|(service_id, device_id)| {
                Some(service_id.to_protocol_address(DeviceId::try_from(device_id).ok()?))
            });

        let cipher = self.cipher(incoming_address.kind());

        let storage = self.storage.clone().expect("initialized storage");

        self.initial_queue_process_state.observe_guid(guid);

        let this = ctx.address();
        ctx.spawn(
            async move {
                let content = match retofu::maybe_reset_identity(&storage, incoming_address.kind(), || async {
                    let mut cipher = cipher.clone();
                    cipher.open_envelope(msg.clone(), &mut rand::rng()).await
                }).await {
                    Ok(Some(content)) => {
                            storage.mark_recipient_registered(content.metadata.sender, true);
                            Some(content)
                        }
                        Ok(None) => {
                            tracing::warn!("Empty envelope");
                            None
                        }
                        // Capture NoSenderKeyState with authenticated sender
                        Err(ServiceError::SignalProtocolError(SignalProtocolError::NoSenderKeyState{distribution_id})) => {
                            if let Some(Ok(sender)) = sender_address {
                            let _span = tracing::warn_span!("handling NoSenderKeyState", %distribution_id, authenticated_sender=%sender).entered();

                            // Best-effort DME (retry receipt) so the sender re-shares its
                            // sender key for `distribution_id`.
                            if let Some(recipient) = ServiceId::parse_from_service_id_string(sender.name()) {
                                let _ = this.try_send(NoSenderKeyDme {
                                    recipient,
                                    failed_device: sender.device_id(),
                                    distribution_id,
                                    failed_timestamp: msg.client_timestamp(),
                                });
                            } else {
                                tracing::warn!(%sender, %distribution_id, "could not parse sender ServiceId; skipping DME");
                            }

                            let _ = this.send(ResetSession::Device(sender)).await;

                            tracing::info!("dropping envelope");
                            } else {
                                tracing::warn!(%distribution_id, "non-sealed sending without clear-text sender when handling NoSenderKeyState");
                            }
                            None
                        }
                        // Capture NoSenderKeyState with sealed sender
                        Err(ServiceError::SealedSenderDecryptionError(SealedSenderDecryptionError {
                            inner: SignalProtocolError::NoSenderKeyState { distribution_id },
                            // Force the sender to be present; this ensures the trust roots have
                            // been validated.
                            sender: Some(sender),
                        })) => {
                            let _span = tracing::warn_span!("handling NoSenderKeyState", %distribution_id, sealed_sender=%sender).entered();

                            // Best-effort DME (retry receipt) so the sender re-shares its
                            // sender key for `distribution_id`.
                            if let Some(recipient) = ServiceId::parse_from_service_id_string(sender.name()) {
                                let _ = this.try_send(NoSenderKeyDme {
                                    recipient,
                                    failed_device: sender.device_id(),
                                    distribution_id,
                                    failed_timestamp: msg.client_timestamp(),
                                });
                            } else {
                                tracing::warn!(%sender, %distribution_id, "could not parse sender ServiceId; skipping DME");
                            }

                            let _ = this.send(ResetSession::Device(sender)).await;

                            tracing::info!("dropping envelope");
                            None
                        }
                        // Capture sessions not existing in both sealed and authenticated cases.
                        Err(ServiceError::SignalProtocolError(SignalProtocolError::SessionNotFound(
                            SessionNotFound { address: Some(sender), .. },
                        ))) |
                            Err(ServiceError::SealedSenderDecryptionError(SealedSenderDecryptionError {
                            inner: SignalProtocolError::SessionNotFound(
                                SessionNotFound { address: Some(sender), .. },
                            ),
                            // Force the sender to be present; this ensures the trust roots have
                            // been validated.  Additionally, the sender is known to be the same as
                            // the one used in the decryption attempt.
                            sender: Some(_),
                        }))  => {
                            let _span = tracing::warn_span!("session not found", %sender).entered();
                            let _ = this.send(ResetSession::Device(sender)).await;

                            tracing::info!("dropping envelope");
                            None
                        }
                        Err(e) => {
                            tracing::error!("Error opening envelope: {:?}", e);
                            None
                        }
                };

                if let Some(content) = content.as_ref() {
                    tracing::trace!(sender = content.metadata.sender.service_id_string(), "opened envelope");
                }

                (content, ack)
            }.instrument(tracing::trace_span!("opening envelope", incoming_address=incoming_address.service_id_string()))
            .into_actor(self)
            .map(move |incoming, act, ctx| {
                let (content, ack) = incoming;
                if let Some(content) = content {
                    act.process_envelope(content, ctx);
                }
                ack.ack();

                act.initial_queue_process_state
                    .processed_guid(guid);

                let inner = act.inner.pinned();
                let mut inner = inner.borrow_mut();
                if act.initial_queue_process_state.is_done() && !inner.queueEmpty {
                    inner.queueEmpty = true;
                    inner.queueEmptyChanged();
                }
            }),
        );
    }

    /// Called when the WebSocket somehow has disconnected.
    fn finished(&mut self, ctx: &mut Self::Context) {
        tracing::debug!("Attempting reconnect");

        // Clear the identified websocket so that future calls wait for reconnection
        self.identified_websocket.send_replace(None);

        self.inner.pinned().borrow_mut().connected = false;
        self.inner.pinned().borrow().connectedChanged();

        ctx.notify(Restart);
    }
}

#[derive(Message)]
#[rtype(result = "Result<VerificationCodeResponse, anyhow::Error>")]
pub struct Register {
    pub phonenumber: PhoneNumber,
    pub transport: VerificationTransport,
    pub captcha: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum VerificationCodeResponse {
    Issued,
    CaptchaRequired,
}

impl Handler<Register> for ClientActor {
    type Result = ResponseActFuture<Self, Result<VerificationCodeResponse, anyhow::Error>>;

    fn handle(&mut self, reg: Register, _ctx: &mut Self::Context) -> Self::Result {
        let Register {
            phonenumber,
            transport,
            captcha,
        } = reg;

        let session = self.registration_session.clone();

        let u_ws = self.unidentified_websocket();

        // XXX add profile key when #192 implemneted
        let registration_procedure = async move {
            let mut u_ws: SignalWebSocket<Unidentified> = u_ws.await?;
            let mut session = if let Some(session) = session {
                session
            } else {
                let number = phonenumber.to_string();
                let carrier = phonenumber.carrier();
                let (mcc, mnc) = if let Some(carrier) = carrier {
                    (Some(&carrier[0..3]), Some(&carrier[3..]))
                } else {
                    (None, None)
                };
                u_ws.create_verification_session(&number, None, mcc, mnc)
                    .await?
            };

            if session.captcha_required() {
                let captcha = captcha
                    .as_deref()
                    .map(|captcha| captcha.trim())
                    .and_then(|captcha| captcha.strip_prefix("signalcaptcha://"));
                session = u_ws
                    .patch_verification_session(&session.id, None, None, None, captcha, None)
                    .await?;
            }

            if session.captcha_required() {
                return Ok((session, VerificationCodeResponse::CaptchaRequired));
            }

            if session.push_challenge_required() {
                anyhow::bail!("Push challenge requested after captcha is accepted.");
            }

            // XXX The server may set `allowed_to_request_code = false` with empty
            //      `requested_information` for reasons that are opaque to us (fraud /
            //      Registration Service state). Signal-Android does *not* pre-bail
            //      here; it proceeds to `POST /session/{id}/code` and reacts to the
            //      429 the server returns. We do the same and let the server's
            //      mapped error drive the UI rather than guessing client-side.
            //      See docs/registration-error-codes.md in libsignal-service-rs.
            if !session.allowed_to_request_code {
                tracing::warn!(
                    session = ?session,
                    "Session is not allowed to request a code; proceeding to /code and letting the server classify the refusal",
                );
            }

            session = u_ws
                .request_verification_code(&session.id, "whisperfish", transport)
                .await?;
            Ok((session, VerificationCodeResponse::Issued))
        };

        Box::pin(
            registration_procedure
                .into_actor(self)
                .map(|result, act, _ctx| {
                    let (session, result) = result?;
                    act.registration_session = Some(session);
                    Ok(result)
                }),
        )
    }
}

#[derive(Message)]
// XXX Refactor this into a ConfirmRegistrationResult struct
#[rtype(result = "Result<(Storage, VerifyAccountResponse, ProfileKey), anyhow::Error>")]
// XXX Maybe we can merge some fields from the linked registration into this struct.
pub struct ConfirmRegistration {
    pub phonenumber: PhoneNumber,
    pub password: String,
    pub storage_password: Option<String>,
    pub confirm_code: String,
}

impl Handler<ConfirmRegistration> for ClientActor {
    // storage, response
    type Result = ResponseActFuture<
        Self,
        Result<(Storage, VerifyAccountResponse, ProfileKey), anyhow::Error>,
    >;

    fn handle(&mut self, confirm: ConfirmRegistration, _ctx: &mut Self::Context) -> Self::Result {
        use libsignal_service::provisioning::*;
        use rand::Rng;

        let ConfirmRegistration {
            phonenumber,
            password,
            storage_password,
            confirm_code,
        } = confirm;

        let registration_id = generate_registration_id(&mut rand::rng());
        let pni_registration_id = generate_registration_id(&mut rand::rng());
        tracing::trace!("registration_id: {}", registration_id);
        tracing::trace!("pni_registration_id: {}", pni_registration_id);

        assert!(
            self.storage.is_none(),
            "Storage already initialized while registering"
        );
        let config = self.config.clone();

        let mut session = self
            .registration_session
            .clone()
            .expect("confirm registration after creating registration session");

        let profile_key = ProfileKey::generate(rand::rng().random());
        let uak = profile_key.derive_access_key().to_vec();

        let u_ws = self.unidentified_websocket();

        let confirmation_procedure = async move {
            let mut u_ws = u_ws.await?;
            let storage_dir = config.get_share_dir().to_owned().into();
            let storage = Storage::new(
                config.clone(),
                &storage_dir,
                storage_password.as_deref(),
                registration_id,
                pni_registration_id,
                &password,
                None,
                None,
            );

            // XXX centralize the place where attributes are generated.
            let account_attrs = AccountAttributes {
                video: false,
                voice: false,
                registration_id,
                fetches_messages: true,
                registration_lock: None,
                unidentified_access_key: Some(uak),
                unrestricted_unidentified_access: false,
                discoverable_by_phone_number: true,
                recovery_password: None,
                capabilities: Some(whisperfish_device_capabilities()),
                name: None, // TODO: implement
                pni_registration_id,
            };
            session = u_ws
                .submit_verification_code(&session.id, &confirm_code)
                .await?;
            if !session.verified {
                anyhow::bail!("Session is not verified");
            }

            // Only now await the Storage,
            // then we know it is not created unless we are 99% sure we'll actually need it.
            let storage = storage.await?;
            let mut aci_store = storage.aci_storage();
            let mut pni_store = storage.pni_storage();

            // XXX: We explicitely opt out of skipping device transfer (the false argument). Double
            //      check whether that's what we want!
            let result = u_ws
                .register_account(
                    &mut rand::rng(),
                    RegistrationMethod::SessionId(&session.id),
                    None, /* No GCM token */
                    account_attrs,
                    &mut aci_store,
                    &mut pni_store,
                    false, /* no device transfer */
                    phonenumber,
                    &password,
                )
                .await?;

            Ok((storage, result, profile_key))
        };

        Box::pin(
            confirmation_procedure
                .into_actor(self)
                .map(move |result, act, _ctx| {
                    let (storage, result, profile_key) = result?;
                    act.registration_session = None;
                    act.storage = Some(storage.clone());
                    Ok((storage, result, profile_key))
                }),
        )
    }
}

#[derive(Message)]
#[rtype(result = "Result<RegisterLinkedResponse, anyhow::Error>")]
pub struct RegisterLinked {
    pub device_name: String,
    pub password: String,
    pub storage_password: Option<String>,
    pub tx_uri: futures::channel::oneshot::Sender<String>,
}

pub struct RegisterLinkedResponse {
    pub storage: Storage,

    pub phone_number: PhoneNumber,
    pub aci_regid: u32,
    pub pni_regid: u32,
    pub device_id: protocol::DeviceId,
    pub service_ids: ServiceIds,
    pub aci_identity_key_pair: protocol::IdentityKeyPair,
    pub pni_identity_key_pair: protocol::IdentityKeyPair,
    pub profile_key: [u8; 32],
    pub read_receipts: bool,
}

impl Handler<RegisterLinked> for ClientActor {
    type Result = ResponseActFuture<Self, Result<RegisterLinkedResponse, anyhow::Error>>;

    fn handle(&mut self, reg: RegisterLinked, _ctx: &mut Self::Context) -> Self::Result {
        use libsignal_service::provisioning::*;

        let service = self.unauthenticated_service();

        let (tx, mut rx) = futures::channel::mpsc::channel(1);

        assert!(
            self.storage.is_none(),
            "Storage already initialized while registering"
        );

        let config = self.config.clone();

        let registration_procedure = async move {
            let share_dir = config.get_share_dir().to_owned().into();
            let storage = Storage::new(
                config.clone(),
                &share_dir,
                reg.storage_password.as_deref(),
                0, // Temporary regids
                0,
                &reg.password,
                None,
                None,
            );
            // XXX This could also be a return value probably.
            let storage = storage.await?;
            let mut tx_uri = Some(reg.tx_uri);
            let mut aci_store = storage.aci_storage();
            let mut pni_store = storage.pni_storage();

            let (fut1, fut2) = future::join(
                link_device(
                    &mut aci_store,
                    &mut pni_store,
                    &mut rand::rng(),
                    service,
                    &reg.password,
                    &reg.device_name,
                    tx,
                ),
                async move {
                    let mut res = Result::<RegisterLinkedResponse, anyhow::Error>::Err(
                        anyhow::Error::msg("Registration timed out"),
                    );
                    while let Some(provisioning_step) = rx.next().await {
                        match provisioning_step {
                            SecondaryDeviceProvisioning::Url(url) => {
                                tracing::info!(
                                    %url,
                                    "generating qrcode from provisioning link",
                                );
                                tx_uri
                                    .take()
                                    .expect("that only one URI is emitted by provisioning code")
                                    .send(url.to_string())
                                    .expect("to forward provisioning URL to caller");
                            }
                            SecondaryDeviceProvisioning::NewDeviceRegistration(
                                NewDeviceRegistration {
                                    phone_number,
                                    device_id,
                                    registration_id: aci_regid,
                                    pni_registration_id: pni_regid,
                                    profile_key: ProfileKey { bytes: profile_key },
                                    service_ids,
                                    aci_private_key,
                                    aci_public_key,
                                    pni_private_key,
                                    pni_public_key,
                                    account_entropy_pool,
                                    // XXX handle backup key
                                    ephemeral_backup_key: _,
                                    read_receipts,
                                },
                            ) => {
                                let aci_identity_key_pair =
                                    protocol::IdentityKeyPair::new(aci_public_key, aci_private_key);
                                let pni_identity_key_pair =
                                    protocol::IdentityKeyPair::new(pni_public_key, pni_private_key);
                                let mut aci_store = storage.aci_storage();
                                let mut pni_store = storage.pni_storage();
                                aci_store.write_local_registration_id(aci_regid).await?;
                                pni_store.write_local_registration_id(pni_regid).await?;
                                aci_store
                                    .write_identity_key_pair(aci_identity_key_pair)
                                    .await?;
                                pni_store
                                    .write_identity_key_pair(pni_identity_key_pair)
                                    .await?;

                                if let Some(pool) = account_entropy_pool {
                                    storage.store_account_entropy_pool(&pool);
                                } else {
                                    tracing::error!(
                                        "Linking without account entropy pool! Continuing anyway."
                                    );
                                }

                                res = Ok(RegisterLinkedResponse {
                                    storage: storage.clone(),
                                    phone_number: PhoneNumber::from_str(&phone_number.to_string())
                                        .unwrap(), // TODO: E164 cleanup
                                    aci_regid,
                                    pni_regid,
                                    device_id,
                                    service_ids,
                                    aci_identity_key_pair,
                                    pni_identity_key_pair,
                                    profile_key,
                                    read_receipts: read_receipts.unwrap_or(false),
                                });
                            }
                        }
                    }
                    res
                },
            )
            .await;

            fut1?;
            fut2
        };

        Box::pin(
            registration_procedure
                .into_actor(self)
                .map(move |result, act, _ctx| {
                    let response = result?;
                    act.storage = Some(response.storage.clone());
                    act.settings
                        .set_enable_read_receipts(response.read_receipts);
                    tracing::info!("Registration successful");
                    Ok(response)
                }),
        )
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct RefreshPreKeys;

/// Java's RefreshPreKeysJob
impl Handler<RefreshPreKeys> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(&mut self, _: RefreshPreKeys, _ctx: &mut Self::Context) -> Self::Result {
        let service = self.authenticated_service();
        let i_ws = self.identified_websocket();
        // XXX add profile key when #192 implemneted
        let storage = self.storage.clone().unwrap();

        let pni_distribution = self.migration_state.pni_distributed();

        let proc = async move {
            let mut am = AccountManager::new(service, i_ws.await?, None);

            let mut aci = storage.aci_storage();
            let mut pni = storage.pni_storage();

            // It's tempting to run those two in parallel,
            // but I'm afraid the pre-key counts are going to be mixed up.
            am.update_pre_key_bundle(&mut aci, ServiceIdKind::Aci, true)
                .await
                .context("refreshing ACI pre keys")?;

            let _pni_distribution = pni_distribution.await;

            am.update_pre_key_bundle(&mut pni, ServiceIdKind::Pni, true)
                .await
                .context("refreshing PNI pre keys")?;
            anyhow::Result::<()>::Ok(())
        }
        .instrument(tracing::trace_span!("RefreshPreKeys"));
        // XXX: store the last refresh time somewhere.

        Box::pin(proc.into_actor(self).map(move |result, _act, _ctx| {
            if let Err(e) = result {
                tracing::error!("refresh pre keys failed: {:#}", e);
            } else {
                tracing::trace!("successfully refreshed prekeys");
            }
        }))
    }
}

// methods called from Qt
impl ClientWorker {
    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn compact_db(&self) {
        let actor = self.actor.clone().unwrap();
        actix::spawn(async move {
            if let Err(e) = actor.send(CompactDb).await {
                tracing::error!("{:?} in compact_db()", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    #[allow(non_snake_case)]
    pub fn fetchAttachment(&self, attachment_id: i32) {
        self.actor
            .as_ref()
            .unwrap()
            .try_send(FetchAttachment { attachment_id })
            .unwrap();
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn reconnect(&self) {
        let actor = self.actor.clone().unwrap();
        actix::spawn(async move {
            if let Err(e) = actor.send(Restart).await {
                tracing::error!("{:?}", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn delete_file(&self, file_name: String) {
        let result = remove_file(&file_name);
        match result {
            Ok(()) => {
                tracing::trace!("Deleted file {}", file_name);
            }
            Err(e) => {
                tracing::trace!("Could not delete file {}: {:?}", file_name, e);
            }
        };
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn refresh_profile(&self, recipient_id: i32) {
        let actor = self.actor.clone().unwrap();
        actix::spawn(async move {
            if let Err(e) = actor
                .send(RefreshProfile::ByRecipientId(recipient_id))
                .await
            {
                tracing::error!("{:?}", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn upload_profile(
        &self,
        given_name: String,
        family_name: String,
        about: String,
        emoji: String,
    ) {
        let actor = self.actor.clone().unwrap();
        actix::spawn(async move {
            if let Err(e) = actor
                .send(UpdateProfile {
                    given_name,
                    family_name,
                    about,
                    emoji,
                })
                .await
            {
                tracing::error!("{:?}", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self, msg_id_list))]
    pub fn mark_messages_read(&self, msg_id_list: QVariantList) {
        let message_ids: Vec<i32> = msg_id_list
            .into_iter()
            .filter_map(|msg_id_qv| match msg_id_qv.user_type() {
                // QMetaType::Int = 2
                2 => Some(msg_id_qv.to_int() as i32),
                // QMetaType::QString = 10
                10 => {
                    let msg_id = msg_id_qv.to_qbytearray().to_string();
                    match msg_id.parse::<i32>() {
                        Ok(id) if id > 0 => Some(id),
                        Ok(msg_id) => {
                            tracing::warn!(%msg_id, "bad numeric message id");
                            None
                        }
                        Err(e) => {
                            tracing::warn!(%msg_id, "non-numeric message id string: {:?}", e);
                            None
                        }
                    }
                }
                qv_type => {
                    tracing::warn!(%qv_type, "message id {:?} has unexpected QVariant type", msg_id_qv);
                    None
                }
            })
            .collect();

        let actor = self.actor.clone().unwrap();
        actix::spawn(async move {
            if let Err(e) = actor.send(MarkMessagesRead(message_ids)).await {
                tracing::error!("{:?}", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    pub fn submit_proof_captcha(&self, token: String, response: String) {
        let actor = self.actor.clone().unwrap();
        let schema = "signalcaptcha://";
        let response = if response.starts_with(schema) {
            response.strip_prefix("signalcaptcha://").unwrap().into()
        } else {
            response
        };
        actix::spawn(async move {
            if let Err(e) = actor
                .send(ProofResponse {
                    kind: "recaptcha".into(),
                    token,
                    response,
                })
                .await
            {
                tracing::error!("{:?}", e);
            }
        });
    }

    #[with_executor]
    #[tracing::instrument(skip(self))]
    fn send_typing_notification(&self, session_id: i32, is_start: bool) {
        if session_id < 0 {
            tracing::warn!("Bad session ID {session_id}, ignoring.");
            return;
        };
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(SendTypingNotification {
                    session_id,
                    is_start,
                })
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn linkRecipient(&self, recipient_id: i32, external_id: String) {
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(LinkRecipient {
                    recipient_id,
                    external_id: Some(external_id),
                })
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn unlinkRecipient(&self, recipient_id: i32) {
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(LinkRecipient {
                    recipient_id,
                    external_id: None,
                })
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn sendConfiguration(&self) {
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(SendConfiguration)
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn handleMessageRequest(&self, recipient_aci: String, action: String) {
        if let Ok(aci) = Uuid::parse_str(recipient_aci.as_str()) {
            match action.as_str() {
                "accept" => {
                    actix::spawn(
                        self.actor
                            .as_ref()
                            .unwrap()
                            .send(MessageRequestAnswer {
                                thread: ThreadIdentifier::Aci(aci),
                                action: MessageRequestAction::Accept,
                            })
                            .map(Result::unwrap),
                    );
                }
                "block" => {
                    actix::spawn(
                        self.actor
                            .as_ref()
                            .unwrap()
                            .send(MessageRequestAnswer {
                                thread: ThreadIdentifier::Aci(aci),
                                action: MessageRequestAction::Block,
                            })
                            .map(Result::unwrap),
                    );
                }
                _ => tracing::warn!(
                    "Unrecognized recipient message request handle action: {}",
                    action
                ),
            }
        } else {
            tracing::warn!("QML requested unparsable ACI for recipient accept/block");
        }
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn updateAnnouncementsOnlyMode(&self, group_id: String, enabled: bool) {
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(UpdateAnnouncementsOnly { group_id, enabled })
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    fn search(&self, search_string: String, session_id: i32) {
        let session = if session_id > -1 {
            Some(session_id)
        } else {
            None
        };
        let text = if !search_string.is_empty() {
            Some(search_string)
        } else {
            None
        };
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(Search(text, session))
                .map(Result::unwrap),
        );
    }

    #[with_executor]
    #[allow(non_snake_case)]
    fn clearSearch(&self) {
        actix::spawn(
            self.actor
                .as_ref()
                .unwrap()
                .send(Search(None, None))
                .map(Result::unwrap),
        );
    }
}

impl Handler<CompactDb> for ClientActor {
    type Result = usize;

    fn handle(&mut self, _: CompactDb, _ctx: &mut Self::Context) -> Self::Result {
        tracing::trace!("handle(CompactDb)");
        let store = self.storage.clone().unwrap();
        store.compact_db()
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct MarkMessagesRead(Vec<i32>);

impl Handler<MarkMessagesRead> for ClientActor {
    type Result = ResponseFuture<()>;

    fn handle(&mut self, read: MarkMessagesRead, ctx: &mut Self::Context) -> Self::Result {
        let read = read.0;
        let storage = self.storage.clone().unwrap();
        let handle = self.message_expiry_notification_handle.clone().unwrap();
        let send_receipts = self.settings.get_enable_read_receipts();
        self.handle_needs_read_receipts(ctx, read.clone(), send_receipts);
        Box::pin(
            async move {
                storage.mark_messages_read_in_ui(read);
                handle.send(()).expect("send messages expiry notification");
            }
            .instrument(tracing::debug_span!("mark messages read")),
        )
    }
}

impl Handler<ProcessCachedReceipts> for ClientActor {
    type Result = ();

    #[tracing::instrument(skip(self, _ctx), fields(timestamp))]
    fn handle(&mut self, msg: ProcessCachedReceipts, _ctx: &mut Self::Context) -> Self::Result {
        let ProcessCachedReceipts { timestamp, .. } = msg;

        tracing::Span::current().record("timestamp", timestamp);

        let Some(receipts) = self.early_receipt_cache.take(timestamp) else {
            return;
        };
        let storage = self.storage.as_mut().unwrap();

        for CachedReceipt {
            receipt,
            metadata,
            created_at,
        } in receipts
        {
            let time_in_cache = Utc::now() - created_at;
            tracing::debug!(%time_in_cache, "processing backlogged receipt");

            let r#type = receipt.r#type();

            let timestamps: Vec<NaiveDateTime> = receipt
                .timestamp
                .into_iter()
                .map(millis_to_naive_chrono)
                .collect();

            match r#type {
                ReceiptType::Delivery => {
                    let _ = storage.mark_messages_delivered(
                        metadata.sender,
                        timestamps,
                        millis_to_naive_chrono(metadata.client_timestamp.timestamp_millis() as u64),
                    );
                }
                ReceiptType::Read => {
                    let _ = storage.mark_messages_read(
                        metadata.sender,
                        timestamps,
                        millis_to_naive_chrono(metadata.client_timestamp.timestamp_millis() as u64),
                    );
                }
                _ => {
                    tracing::warn!("Unimplemented ReceiptType: {:?}", r#type);
                }
            }
        }
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct ProofRequired {
    token: String,
    kind: String,
}

impl Handler<ProofRequired> for ClientActor {
    type Result = ();

    fn handle(&mut self, proof: ProofRequired, _ctx: &mut Self::Context) -> Self::Result {
        self.inner
            .pinned()
            .borrow()
            .proofRequested(proof.token.into(), proof.kind.into());
    }
}

#[allow(unused)]
#[derive(Message)]
#[rtype(result = "()")]
pub struct ProofResponse {
    kind: String,
    token: String,
    response: String,
}

impl Handler<ProofResponse> for ClientActor {
    type Result = ResponseActFuture<Self, ()>;

    fn handle(&mut self, proof: ProofResponse, ctx: &mut Self::Context) -> Self::Result {
        let span = tracing::trace_span!("handle ProofResponse");

        let storage = self.storage.clone().unwrap();
        let profile_key = storage.fetch_self_recipient_profile_key().map(|bytes| {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            ProfileKey::create(key)
        });

        let cred = self.credentials.clone();
        let mut service = self.authenticated_service();

        let proc = async move {
            let i_ws: SignalWebSocket<Identified> = service
                .ws("/v1/websocket/", "/v1/keepalive", &[], cred)
                .await?;
            let mut am = AccountManager::new(service, i_ws, profile_key);
            am.submit_recaptcha_challenge(&proof.token, &proof.response)
                .await
        }
        .instrument(span);

        let addr = ctx.address();

        Box::pin(proc.into_actor(self).map(move |result, _act, _ctx| {
            actix::spawn(async move {
                if let Err(e) = result {
                    tracing::error!("Error sending signalcaptcha proof: {}", e);
                    addr.send(ProofAccepted { result: false }).await
                } else {
                    tracing::trace!("Successfully sent signalcaptcha proof");
                    addr.send(ProofAccepted { result: true }).await
                }
            });
        }))
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct ProofAccepted {
    result: bool,
}

impl Handler<ProofAccepted> for ClientActor {
    type Result = ();

    fn handle(&mut self, accepted: ProofAccepted, _ctx: &mut Self::Context) {
        self.inner
            .pinned()
            .borrow_mut()
            .proofCaptchaResult(accepted.result);
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct DeleteMessage(pub i32);

impl Handler<DeleteMessage> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        DeleteMessage(id): DeleteMessage,
        _ctx: &mut Self::Context,
    ) -> Self::Result {
        self.storage.as_mut().unwrap().delete_message(id);
    }
}

#[derive(actix::Message)]
#[rtype(result = "()")]
pub struct DeleteMessageForAll(pub i32);

impl Handler<DeleteMessageForAll> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        DeleteMessageForAll(id): DeleteMessageForAll,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        self.clear_transient_timstamps();

        let storage = self.storage.as_mut().unwrap();
        let profile_key = storage.fetch_self_recipient_profile_key();

        let message = storage
            .fetch_message_by_id(id)
            .expect("message to delete by id");
        let session = storage
            .fetch_session_by_id(message.session_id)
            .expect("session to delete message from by id");

        // Mirrors Android's RemoteDeleteSendJob: refuse remote deletes in
        // terminated groups.
        if let SessionType::GroupV2(group) = &session.r#type
            && group.terminated
        {
            tracing::warn!(
                "Refusing remote delete in terminated group {} (session {})",
                group.id,
                session.id
            );
            return;
        }

        let now = Utc::now().timestamp_millis() as u64;
        self.transient_timestamps.insert(now);

        let delete_message = DeliverMessage {
            content: DataMessage {
                group_v2: session.group_context_v2(),
                profile_key,
                timestamp: Some(now),
                delete: Some(Delete {
                    target_sent_timestamp: Some(naive_chrono_to_millis(message.server_timestamp)),
                }),
                required_protocol_version: Some(4),
                ..Default::default()
            },
            for_story: false,
            timestamp: now,
            online: false,
            destination: session.r#type.into(),
        };

        // XXX: We can't get a result back, I think we should?
        ctx.notify(delete_message);
        storage.delete_message(message.id);
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct ExportAttachment {
    pub attachment_id: i32,
}

impl Handler<ExportAttachment> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        ExportAttachment { attachment_id }: ExportAttachment,
        _ctx: &mut Self::Context,
    ) {
        let storage = self.storage.as_mut().unwrap();

        let Some(attachment) = storage.fetch_attachment(attachment_id) else {
            tracing::error!(
                "Attachment id {} doesn't exist, can't export it!",
                attachment_id
            );
            return;
        };

        let id = attachment.id;

        let Some(mut target_dir) = (if attachment.content_type.starts_with("image") {
            dirs::picture_dir()
        } else if attachment.content_type.starts_with("audio") {
            dirs::audio_dir()
        } else if attachment.content_type.starts_with("video") {
            dirs::video_dir()
        } else {
            dirs::download_dir()
        }) else {
            tracing::error!("Could not find target directory for attachment {id}");
            return;
        };
        target_dir = target_dir.join("Whisperfish");

        for (path, att_type) in [
            (&attachment.absolute_original_path(), "original"),
            (&attachment.absolute_attachment_path(), "attached"),
        ] {
            let Some(path) = path else {
                tracing::error!("Attachment {id} doesn't have {att_type} path.");
                continue;
            };
            let path = path.to_string();

            let source = PathBuf::from_str(&path).unwrap();
            if !source.exists() {
                tracing::error!("Attachment {id} {att_type} file '{path}' doesn't exist.");
                continue;
            }

            if !std::path::Path::exists(&target_dir) && std::fs::create_dir(&target_dir).is_err() {
                tracing::error!(
                    "Couldn't create directory {}, can't export attachment!",
                    target_dir.to_string_lossy()
                );
                return;
            }

            let free_space = fs2::free_space(&target_dir).expect("checking free space");
            let file_size = std::fs::metadata(&source)
                .expect("attachment file size")
                .len();
            if (free_space - file_size) < (100 * 1024 * 1024) {
                // 100 MiB
                tracing::warn!(
                    "Not enough free space after copying, not exporting the attachment!"
                );
                // In theory the next attachment file could be smaller and fit,
                // but it free space is that scarce already, don't even try.
                return;
            };

            let mut target_file = match &attachment.file_name {
                Some(name) => target_dir.join(name),
                None => target_dir.join(source.file_name().unwrap()),
            };

            let basename = target_file
                .file_stem()
                .expect("attachment filename (before the dot)")
                .to_owned();
            let basename = basename.to_str().unwrap();
            let mut count = 0;
            while target_file.exists() {
                count += 1;
                if target_file.extension().is_some() {
                    target_file.set_file_name(format!(
                        "{}-{}.{}",
                        basename,
                        count,
                        target_file.extension().unwrap().to_str().unwrap()
                    ));
                } else {
                    target_file.set_file_name(format!("{}-{}", basename, count));
                }
            }
            let target = target_file.to_str().unwrap();

            match std::fs::copy(source, target) {
                Err(e) => tracing::trace!("Copying attachment failed: {}", e),
                Ok(size) => {
                    tracing::trace!(
                        "Attachent {} {} file exported to {} ({} bytes)",
                        attachment_id,
                        att_type,
                        target,
                        size
                    );
                    return;
                }
            };
        }
        tracing::error!("Attachment id {id} could not be exported.");
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct LinkRecipient {
    pub recipient_id: i32,
    pub external_id: Option<String>,
}

impl Handler<LinkRecipient> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        LinkRecipient {
            recipient_id,
            external_id,
        }: LinkRecipient,
        _ctx: &mut Self::Context,
    ) {
        let storage = self.storage.as_mut().unwrap();
        storage.set_recipient_external_id(recipient_id, external_id);
    }
}

#[derive(Message)]
#[rtype(result = "()")]
pub struct SendConfiguration;

impl Handler<SendConfiguration> for ClientActor {
    type Result = ();

    fn handle(&mut self, _: SendConfiguration, _ctx: &mut Self::Context) {
        if self.config.get_device_id() != *DEFAULT_DEVICE_ID {
            tracing::info!("Not the primary device, ignoring SendConfiguration request");
            return;
        };
        let sender = self.message_sender();
        let configuration = self.get_configuration();

        actix::spawn(async move {
            let mut sender = sender.await.unwrap();

            sender
                .send_sync_message(configuration)
                .await
                .expect("send configuration");
        });
    }
}

#[derive(Message)]
#[rtype(result = "()")]
/// Set or unset group announcements only mode
pub struct UpdateAnnouncementsOnly {
    pub group_id: String,
    pub enabled: bool,
}

impl Handler<UpdateAnnouncementsOnly> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        UpdateAnnouncementsOnly { group_id, enabled }: UpdateAnnouncementsOnly,
        _ctx: &mut Self::Context,
    ) {
        let storage = self.storage.as_mut().unwrap().clone();
        let Some(group_v2) = storage.fetch_group_by_group_v2_id(&group_id) else {
            tracing::error!("No such group: '{}'", group_id);
            return;
        };
        let Some(self_member) = storage.fetch_group_v2_self_member(&group_id) else {
            tracing::error!("You are not a member of the group '{}'", group_v2.name);
            return;
        };
        if self_member.role < libsignal_service::proto::member::Role::Administrator as i32 {
            tracing::error!("You are not admin in the group '{}'", group_v2.name);
            return;
        }
        storage.update_group_v2_announcement_only(&group_v2, enabled);
        storage.observe_update(
            whisperfish_store::schema::group_v2s::dsl::group_v2s,
            group_id,
        );
        // TODO: libsignal-service-rs doesn't support sending group updates
        tracing::warn!("Sending group changes is not yet supported. Changes are local only.");
    }
}

#[derive(Message)]
#[rtype(result = "()")]
/// Set recipient into accepted or blocked state
pub struct MessageRequestAnswer {
    pub thread: ThreadIdentifier,
    pub action: MessageRequestAction,
}

impl Handler<MessageRequestAnswer> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        MessageRequestAnswer { thread, action }: MessageRequestAnswer,
        _ctx: &mut Self::Context,
    ) {
        let storage = self.storage.as_mut().unwrap().clone();
        match thread {
            ThreadIdentifier::Aci(aci) => {
                let address = Aci::from(aci);
                match action {
                    MessageRequestAction::Accept => {
                        storage.mark_recipient_accepted(&address.into());
                    }
                    MessageRequestAction::Block => {
                        storage.mark_recipient_blocked_by_address(&address.into());
                    }
                    _ => {
                        tracing::error!("Unimplemented message request action: {:?}", action);
                        return;
                    }
                }
            }
            ThreadIdentifier::Group(_group) => {
                tracing::warn!(
                    "Group message request responses are not yet implemented. Please upvote bug #327"
                );
                return;
            }
        }

        let own_addr = Aci::from(self.config.get_aci().expect("valid uuid at this point"));
        let sender = self.message_sender();
        actix::spawn(async move {
            let sender = sender.await;
            if let Err(e) = sender {
                tracing::error!("message sender failed: {}", e);
                return;
            }
            let mut sender = sender.unwrap();

            let result = sender
                .send_message_request_response(&own_addr.into(), &thread, action)
                .await;

            if let Err(e) = result {
                tracing::error!("message request response failed: {}", e);
            }
        });
    }
}

#[derive(Message)]
#[rtype(result = "()")]
/// Search with message contents (or clear results if not given),
/// and from a certain session (or all sessions if not given).
pub struct Search(Option<String>, Option<i32>);

impl Handler<Search> for ClientActor {
    type Result = ();

    fn handle(
        &mut self,
        Search {
            0: search_text,
            1: session_id,
        }: Search,
        _ctx: &mut Self::Context,
    ) {
        let mut search_results = QVariantList::default();

        let Some(search_text) = search_text else {
            self.inner.pinned().borrow_mut().searchResults = search_results;
            self.inner.pinned().borrow_mut().searchResultsChanged();
            return;
        };

        let storage = self.storage.as_mut().unwrap().clone();
        let messages = storage.search_messages(&search_text, session_id);

        if messages.is_empty() {
            self.inner.pinned().borrow_mut().searchResults = search_results;
            self.inner.pinned().borrow_mut().searchResultsChanged();
            return;
        }

        let sessions = storage.fetch_sessions();
        let mut s_map: HashMap<i32, orm::Session> = HashMap::with_capacity(sessions.len());
        for s in sessions {
            s_map.insert(s.id, s);
        }

        let self_recipient_id = storage.fetch_self_recipient_id();
        let recipients = storage.fetch_recipients();
        let mut r_map: HashMap<i32, orm::Recipient> = HashMap::with_capacity(recipients.len());
        for r in recipients {
            r_map.insert(r.id, r);
        }

        for m in messages {
            let Some(s) = s_map.get(&m.session_id) else {
                tracing::error!(
                    "Session {} for message {} doesn't exist?",
                    m.session_id,
                    m.id
                );
                continue;
            };
            let (chat_name, sender_name) = match &s.r#type {
                SessionType::GroupV1(_) => continue,
                SessionType::GroupV2(g) => {
                    let grp_r = r_map
                        .get(&m.sender_recipient_id.unwrap_or(self_recipient_id))
                        .unwrap();
                    (
                        g.name.to_owned(),
                        grp_r
                            .profile_joined_name
                            .to_owned()
                            .unwrap_or_else(|| grp_r.e164_or_address()),
                    )
                }
                SessionType::DirectMessage(dm_r) => {
                    let a = dm_r
                        .profile_joined_name
                        .to_owned()
                        .unwrap_or_else(|| dm_r.e164_or_address());
                    let b = r_map
                        .get(
                            &(if m.is_outbound {
                                m.sender_recipient_id.unwrap()
                            } else {
                                self_recipient_id
                            }),
                        )
                        .map(|snd_r| {
                            snd_r
                                .profile_joined_name
                                .to_owned()
                                .unwrap_or_else(|| snd_r.e164_or_address())
                        })
                        .unwrap();
                    if m.is_outbound { (a, b) } else { (b, a) }
                }
            };

            let mut result = QVariantMap::default();
            result.insert("messageId".into(), QVariant::from(m.id));
            result.insert("sessionId".into(), QVariant::from(m.session_id));
            result.insert("isOutbound".into(), QVariant::from(m.is_outbound));
            result.insert("chatName".into(), chat_name.to_qvariant());
            result.insert("senderName".into(), sender_name.to_qvariant());
            result.insert("text".into(), m.text.unwrap().to_qvariant());
            result.insert(
                "timestamp".into(),
                m.server_timestamp.to_string().to_qvariant(),
            );
            search_results.push(result.to_qvariant());
        }
        self.inner.pinned().borrow_mut().searchResults = search_results;
        self.inner.pinned().borrow_mut().searchResultsChanged();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_state_empty_queue_is_done_on_signal() {
        let mut state = QueueProcessState::default();

        state.observe_signal();

        assert!(state.is_done());
    }

    #[test]
    fn queue_state_is_done_when_signal_follows_the_last_envelope() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut state = QueueProcessState::default();

        state.observe_guid(a);
        state.observe_guid(b);
        state.processed_guid(a);
        state.processed_guid(b);
        assert!(!state.is_done());

        state.observe_signal();

        assert!(state.is_done());
    }

    #[test]
    fn queue_state_waits_for_envelopes_still_in_progress() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut state = QueueProcessState::default();

        state.observe_guid(a);
        state.observe_guid(b);
        state.processed_guid(a);
        state.observe_signal();
        assert!(!state.is_done());

        state.processed_guid(b);

        assert!(state.is_done());
    }

    #[test]
    fn queue_state_ignores_envelopes_after_the_signal() {
        let (a, late) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut state = QueueProcessState::default();

        state.observe_guid(a);
        state.observe_signal();
        state.observe_guid(late);
        state.processed_guid(a);

        assert!(state.is_done());
    }

    #[test]
    fn queue_message_without_attachments() {
        let attachments = vec![];
        let q = QueueMessage {
            attachments,
            session_id: 8,
            message: "Lorem ipsum dolor sit amet".into(),
            quote: 12,
            is_voice_note: false,
        };
        assert_eq!(
            format!("{}", q),
            "QueueMessage { session_id: 8, message: \"Lorem ips...\", quote: 12, attachments: \"[]\", is_voice_note: false }"
        );
    }

    #[test]
    fn queue_message_with_one_attachment() {
        let attachments = vec![NewAttachment {
            path: "/path/to/pic.jpg".into(),
            mime_type: "image/jpeg".into(),
        }];
        let q = QueueMessage {
            attachments,
            session_id: 8,
            message: "Lorem ipsum dolor sit amet".into(),
            quote: 12,
            is_voice_note: false,
        };
        assert_eq!(
            format!("{}", q),
            "QueueMessage { session_id: 8, message: \"Lorem ips...\", quote: 12, attachments: \"[NewAttachment { path: \"/path/to/pic.jpg\", mime_type: \"image/jpeg\" }]\", is_voice_note: false }"
        );
    }

    #[test]
    fn queue_message_with_multiple_attachments() {
        let attachments = vec![
            NewAttachment {
                path: "/path/to/pic.jpg".into(),
                mime_type: "image/jpeg".into(),
            },
            NewAttachment {
                path: "/path/to/audio.mp3".into(),
                mime_type: "audio/mpeg".into(),
            },
        ];
        let q = QueueMessage {
            attachments,
            session_id: 8,
            message: "Lorem ipsum dolor sit amet".into(),
            quote: 12,
            is_voice_note: false,
        };
        assert_eq!(
            format!("{}", q),
            "QueueMessage { session_id: 8, message: \"Lorem ips...\", quote: 12, attachments: \"[NewAttachment { path: \"/path/to/pic.jpg\", mime_type: \"image/jpeg\" }, NewAttachment { path: \"/path/to/audio.mp3\", mime_type: \"audio/mpeg\" }]\", is_voice_note: false }"
        );
    }
}
