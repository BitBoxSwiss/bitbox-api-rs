// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::runtime::DefaultRuntime;
use async_trait::async_trait;
use futures_channel::oneshot;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Context;

#[derive(Clone)]
struct TestConfig(Arc<Mutex<ConfigState>>);

struct ConfigState {
    data: NoiseConfigData,
    writes: usize,
    fail_writes: bool,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(ConfigState {
            // Preserve an existing host identity and an unrelated trusted peer in every case.
            data: NoiseConfigData {
                app_static_privkey: Some([7; 32]),
                device_static_pubkeys: vec![vec![3; 32]],
            },
            writes: 0,
            fail_writes: false,
        })))
    }
}

impl Threading for TestConfig {}

impl NoiseConfig for TestConfig {
    fn read_config(&self) -> Result<NoiseConfigData, ConfigError> {
        Ok(self.0.lock().unwrap().data.clone())
    }

    fn store_config(&self, data: &NoiseConfigData) -> Result<(), ConfigError> {
        let mut state = self.0.lock().unwrap();
        state.writes += 1;
        if state.fail_writes {
            return Err(ConfigError("storage unavailable".into()));
        }
        state.data = data.clone();
        Ok(())
    }
}

impl TestConfig {
    fn assert_unchanged(&self) {
        let state = self.0.lock().unwrap();
        assert_eq!(state.writes, 0);
        assert_eq!(state.data.app_static_privkey, Some([7; 32]));
        assert_eq!(state.data.device_static_pubkeys, vec![vec![3; 32]]);
    }
}

#[derive(Clone, Copy)]
enum PeerConfirmation {
    Accept,
    Reject,
    ReadError,
}

struct PeerState {
    noise: HandshakeState,
    verification_required: bool,
    confirmation: PeerConfirmation,
    confirmation_requests: usize,
}

struct TestPeer(Arc<Mutex<PeerState>>);

impl Threading for TestPeer {}

// Exercise the real Noise handshake and pairing state machine at the HWW framing boundary.
// A peer's confirmation is independent of the local user's decision.
#[cfg_attr(feature = "multithreaded", async_trait)]
#[cfg_attr(not(feature = "multithreaded"), async_trait(?Send))]
impl ReadWrite for TestPeer {
    fn write(&self, _msg: &[u8]) -> Result<usize, CommunicationError> {
        unreachable!("query is implemented directly")
    }

    async fn read(&self) -> Result<Vec<u8>, CommunicationError> {
        unreachable!("query is implemented directly")
    }

    async fn query(&self, msg: &[u8]) -> Result<Vec<u8>, CommunicationError> {
        let mut peer = self.0.lock().unwrap();
        match msg {
            [b'i'] => Ok(b"\x07v9.26.0\x00\x00\x01\x01".to_vec()),
            [0, OP_UNLOCK] | [0, OP_I_CAN_HAS_HANDSHAEK] => Ok(vec![0, RESPONSE_SUCCESS]),
            [0, OP_HER_COMEZ_TEH_HANDSHAEK, message @ ..] => {
                peer.noise.read_message_vec(message).unwrap();
                let mut response = vec![0, RESPONSE_SUCCESS];
                if peer.noise.completed() {
                    response.push(u8::from(peer.verification_required));
                } else {
                    response.extend(peer.noise.write_message_vec(b"").unwrap());
                }
                Ok(response)
            }
            [0, OP_I_CAN_HAS_PAIRIN_VERIFICASHUN] => {
                peer.confirmation_requests += 1;
                match peer.confirmation {
                    PeerConfirmation::Accept => Ok(vec![0, RESPONSE_SUCCESS]),
                    PeerConfirmation::Reject => Ok(vec![0, 1]),
                    PeerConfirmation::ReadError => Err(CommunicationError::Read),
                }
            }
            _ => panic!("unexpected request: {msg:?}"),
        }
    }
}

fn peer_key() -> [u8; 32] {
    noise_rust_crypto::X25519::pubkey(&noise_rust_crypto::sensitive::Sensitive::from(
        [11; 32].into(),
    ))
}

async fn pairing(
    config: Box<dyn NoiseConfig>,
    verification_required: bool,
    confirmation: PeerConfirmation,
) -> (PairingBitBox<DefaultRuntime>, Arc<Mutex<PeerState>>) {
    let peer = Arc::new(Mutex::new(PeerState {
        noise: HandshakeState::new(
            noise_protocol::patterns::noise_xx(),
            false,
            b"Noise_XX_25519_ChaChaPoly_SHA256",
            Some(noise_rust_crypto::sensitive::Sensitive::from(
                [11; 32].into(),
            )),
            None,
            None,
            None,
        ),
        verification_required,
        confirmation,
        confirmation_requests: 0,
    }));
    let bitbox = BitBox {
        communication: HwwCommunication::<DefaultRuntime>::from(Box::new(TestPeer(peer.clone())))
            .await
            .unwrap(),
        noise_config: config,
    };
    (bitbox.unlock_and_pair().await.unwrap(), peer)
}

fn assert_pending<F: Future>(future: Pin<&mut F>) {
    let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
    assert!(future.poll(&mut context).is_pending());
}

#[tokio::test]
async fn peer_is_trusted_only_after_host_approval() {
    let config = TestConfig::default();
    let (bitbox, peer) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(bitbox.get_pairing_code().is_some());
    let (approve, approval) = oneshot::channel();
    let mut confirmation = Box::pin(bitbox.wait_confirm(|| async {
        assert_eq!(peer.lock().unwrap().confirmation_requests, 1);
        approval.await.unwrap()
    }));

    assert_pending(confirmation.as_mut());
    config.assert_unchanged();
    approve.send(true).unwrap();
    confirmation.await.unwrap();
    assert_eq!(config.0.lock().unwrap().writes, 1);
    assert_eq!(
        config.read_config().unwrap().device_static_pubkeys,
        vec![vec![3; 32], peer_key().to_vec()]
    );
    assert_eq!(
        config.read_config().unwrap().app_static_privkey,
        Some([7; 32])
    );

    // Reconnecting to the approved peer needs no further local or device confirmation.
    let (bitbox, peer) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(bitbox.get_pairing_code().is_none());
    bitbox
        .wait_confirm(|| async { panic!("already verified") })
        .await
        .unwrap();
    assert_eq!(peer.lock().unwrap().confirmation_requests, 0);
    assert_eq!(config.0.lock().unwrap().writes, 1);
}

#[tokio::test]
async fn host_rejection_does_not_trust_peer_on_reconnect() {
    let config = TestConfig::default();
    let (bitbox, peer) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(matches!(
        bitbox.wait_confirm(|| async { false }).await,
        Err(Error::NoisePairingRejected)
    ));
    assert_eq!(peer.lock().unwrap().confirmation_requests, 1);
    config.assert_unchanged();

    let (bitbox, _) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(bitbox.get_pairing_code().is_some());
    config.assert_unchanged();
}

#[tokio::test]
async fn cancelling_host_approval_does_not_trust_peer() {
    let config = TestConfig::default();
    let (bitbox, peer) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    let mut confirmation = Box::pin(bitbox.wait_confirm(std::future::pending));
    assert_pending(confirmation.as_mut());
    assert_eq!(peer.lock().unwrap().confirmation_requests, 1);
    config.assert_unchanged();
    drop(confirmation);
    config.assert_unchanged();

    let (bitbox, _) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(bitbox.get_pairing_code().is_some());
}

#[tokio::test]
async fn failed_device_confirmation_does_not_request_host_approval() {
    for response in [PeerConfirmation::Reject, PeerConfirmation::ReadError] {
        let config = TestConfig::default();
        let (bitbox, _) = pairing(Box::new(config.clone()), false, response).await;
        let result = bitbox
            .wait_confirm(|| async { panic!("device confirmation failed") })
            .await;
        match response {
            PeerConfirmation::Reject => assert!(matches!(result, Err(Error::NoisePairingRejected))),
            PeerConfirmation::ReadError => {
                assert!(matches!(
                    result,
                    Err(Error::Communication(CommunicationError::Read))
                ))
            }
            PeerConfirmation::Accept => unreachable!(),
        }
        config.assert_unchanged();
    }
}

#[tokio::test]
async fn failed_persistence_does_not_return_paired_client() {
    let config = TestConfig::default();
    config.0.lock().unwrap().fail_writes = true;
    let (bitbox, _) = pairing(Box::new(config.clone()), false, PeerConfirmation::Accept).await;
    assert!(matches!(
        bitbox.wait_confirm(|| async { true }).await,
        Err(Error::NoiseConfig(_))
    ));
    assert_eq!(config.0.lock().unwrap().writes, 1);
    assert_eq!(
        config.read_config().unwrap().device_static_pubkeys,
        vec![vec![3; 32]]
    );
    assert_eq!(
        config.read_config().unwrap().app_static_privkey,
        Some([7; 32])
    );
}

#[tokio::test]
async fn uncached_pairing_still_requires_host_approval() {
    let (bitbox, _) = pairing(
        Box::new(NoiseConfigNoCache),
        false,
        PeerConfirmation::Accept,
    )
    .await;
    assert!(bitbox.get_pairing_code().is_some());
    assert!(matches!(
        bitbox.wait_confirm(|| async { false }).await,
        Err(Error::NoisePairingRejected)
    ));
    let (bitbox, _) = pairing(
        Box::new(NoiseConfigNoCache),
        false,
        PeerConfirmation::Accept,
    )
    .await;
    bitbox.wait_confirm(|| async { true }).await.unwrap();
}

#[tokio::test]
async fn device_can_require_new_approval_for_a_known_peer() {
    let config = TestConfig::default();
    config
        .0
        .lock()
        .unwrap()
        .data
        .add_device_static_pubkey(&peer_key());
    let before = config.read_config().unwrap();
    let (bitbox, peer) = pairing(Box::new(config.clone()), true, PeerConfirmation::Accept).await;
    assert!(bitbox.get_pairing_code().is_some());
    assert!(matches!(
        bitbox.wait_confirm(|| async { false }).await,
        Err(Error::NoisePairingRejected)
    ));
    assert_eq!(peer.lock().unwrap().confirmation_requests, 1);
    assert_eq!(config.0.lock().unwrap().writes, 0);
    assert_eq!(
        config.read_config().unwrap().device_static_pubkeys,
        before.device_static_pubkeys
    );
}
