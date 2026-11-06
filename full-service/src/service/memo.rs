use crate::{
    db::{account::AccountModel, models::Txo, txo::TxoModel, WalletDbError},
    service::{
        hardware_wallet::{get_view_only_subaddress_keys, HardwareWalletServiceError},
        ledger::{LedgerService, LedgerServiceError},
    },
    util::b58::{b58_decode_public_address, B58Error},
    WalletService,
};
use async_trait::async_trait;
use displaydoc::Display;
use mc_account_keys::{PublicAddress, ViewAccountKey};
use mc_connection::{BlockchainConnection, UserTxConnection};
use mc_crypto_keys::{CompressedRistrettoPublic, RistrettoPrivate, RistrettoPublic};
use mc_fog_report_validation::FogPubkeyResolver;
use mc_transaction_core::MemoPayload;
use mc_transaction_extra::{MemoDecodingError, MemoType, UnusedMemo};
use std::{convert::TryFrom, ops::DerefMut};

#[derive(Display, Debug)]
#[allow(clippy::large_enum_variant, clippy::result_large_err)]
pub enum MemoServiceError {
    /// WalletDb: {0}
    WalletDb(WalletDbError),

    /// B58: {0}
    B58(B58Error),

    /// Decode: {0}
    Decode(mc_util_serial::DecodeError),

    ///LedgerService: {0}
    LedgerService(LedgerServiceError),

    /// Key: {0}
    Key(mc_crypto_keys::KeyError),

    /// MemoDecoding: {0}
    MemoDecoding(MemoDecodingError),

    /// Invalid memo type for validation, expecting AuthenticatedSenderMemo.
    InvalidMemoTypeForValidation,

    /// Unknown subaddress index for txo_id {0}. Can't validate.
    TxoOrphaned(String),

    /// HardwareWallet: {0}
    HardwareWallet(HardwareWalletServiceError),

    /// Cannot validate sender memos for a non-hardware view only account.
    ViewOnlyAccountNotSupported,
}

impl From<HardwareWalletServiceError> for MemoServiceError {
    fn from(src: HardwareWalletServiceError) -> Self {
        Self::HardwareWallet(src)
    }
}

impl From<WalletDbError> for MemoServiceError {
    fn from(src: WalletDbError) -> Self {
        Self::WalletDb(src)
    }
}

impl From<B58Error> for MemoServiceError {
    fn from(src: B58Error) -> Self {
        Self::B58(src)
    }
}

impl From<mc_util_serial::DecodeError> for MemoServiceError {
    fn from(src: mc_util_serial::DecodeError) -> Self {
        Self::Decode(src)
    }
}

impl From<LedgerServiceError> for MemoServiceError {
    fn from(src: LedgerServiceError) -> Self {
        Self::LedgerService(src)
    }
}

impl From<mc_crypto_keys::KeyError> for MemoServiceError {
    fn from(src: mc_crypto_keys::KeyError) -> Self {
        Self::Key(src)
    }
}

impl From<MemoDecodingError> for MemoServiceError {
    fn from(src: MemoDecodingError) -> Self {
        Self::MemoDecoding(src)
    }
}

#[async_trait]
pub trait MemoService {
    /// Validate the authenticated sender memo of a received txo.
    ///
    /// For an account managed by a hardware wallet the device must be
    /// connected: the subaddress view private key is requested from it, which
    /// may require approval on the device.
    async fn validate_sender_memo(
        &self,
        txo_id_hex: &str,
        sender_address: &str,
    ) -> Result<bool, MemoServiceError>;
}

#[async_trait]
impl<T, FPR> MemoService for WalletService<T, FPR>
where
    T: BlockchainConnection + UserTxConnection + 'static,
    FPR: FogPubkeyResolver + Send + Sync + 'static,
{
    // validate_sender_memo
    //
    // validating the sender memo includes:
    // 1. Is there a sender memo?
    // 2. Does the provided sender public address hash to the same value as the
    //    memo's sender address hash?
    // 3. When we recreate the HMAC, does it match the HMAC conveyed in the memo?
    async fn validate_sender_memo(
        &self,
        txo_id_hex: &str,
        sender_address: &str,
    ) -> Result<bool, MemoServiceError> {
        let sender_address = b58_decode_public_address(sender_address)?;

        // Do all database work up front, so that no connection is held while
        // waiting on a hardware wallet.
        let (account, subaddress_index) = {
            let mut pooled_conn = self.get_pooled_conn()?;
            let conn = pooled_conn.deref_mut();

            let txo = Txo::get(txo_id_hex, conn)?;
            let Some(account) = txo.account(conn)? else {
                return Ok(false);
            };

            // validating the HMAC requires the receipient's subaddress
            // view private key, so fetch the recipient subaddress_index
            // of the txo, and fail if this is not available (orphaned txo)
            let Some(subaddress_index) = txo.subaddress_index else {
                return Err(MemoServiceError::TxoOrphaned(txo_id_hex.to_string()));
            };

            (account, subaddress_index as u64)
        };

        // The subaddress view private key is derived from both the view and
        // the spend private keys, so a view only account cannot compute it.
        // A hardware wallet can provide it; otherwise we cannot validate.
        if account.view_only && !account.managed_by_hardware_wallet {
            return Err(MemoServiceError::ViewOnlyAccountNotSupported);
        }

        let tx_out = self.get_txo_object(txo_id_hex)?;
        let shared_secret =
            account.get_shared_secret(&RistrettoPublic::try_from(&tx_out.public_key)?)?;
        let memo_payload = match tx_out.e_memo {
            Some(e_memo) => e_memo.decrypt(&shared_secret),
            None => UnusedMemo.into(),
        };

        let subaddress_view_private = if !account.view_only {
            account
                .account_key()?
                .subaddress_view_private(subaddress_index)
        } else {
            let subaddress_keys = get_view_only_subaddress_keys(subaddress_index).await?;
            let subaddress_view_private = subaddress_keys.view_private.clone().inner();
            check_subaddress_view_private(
                &account.view_account_key()?,
                subaddress_index,
                &subaddress_view_private,
            )?;
            subaddress_view_private
        };

        validate_sender_memo_payload(
            &memo_payload,
            &sender_address,
            &subaddress_view_private,
            &tx_out.public_key,
        )
    }
}

/// Check that a subaddress view private key obtained from a hardware wallet
/// belongs to the given account, i.e. that the connected device is the one
/// that manages it.
fn check_subaddress_view_private(
    view_account_key: &ViewAccountKey,
    subaddress_index: u64,
    subaddress_view_private: &RistrettoPrivate,
) -> Result<(), MemoServiceError> {
    let expected = view_account_key.subaddress(subaddress_index);
    if RistrettoPublic::from(subaddress_view_private) != *expected.view_public_key() {
        return Err(HardwareWalletServiceError::CredentialMismatch.into());
    }
    Ok(())
}

/// Validate a decrypted authenticated sender memo against the claimed sender
/// address, using the recipient's subaddress view private key.
fn validate_sender_memo_payload(
    memo_payload: &MemoPayload,
    sender_address: &PublicAddress,
    subaddress_view_private: &RistrettoPrivate,
    tx_out_public_key: &CompressedRistrettoPublic,
) -> Result<bool, MemoServiceError> {
    let validated = match MemoType::try_from(memo_payload)? {
        MemoType::AuthenticatedSender(memo) => {
            memo.validate(sender_address, subaddress_view_private, tx_out_public_key)
        }
        MemoType::AuthenticatedSenderWithPaymentIntentId(memo) => {
            memo.validate(sender_address, subaddress_view_private, tx_out_public_key)
        }
        MemoType::AuthenticatedSenderWithPaymentRequestId(memo) => {
            memo.validate(sender_address, subaddress_view_private, tx_out_public_key)
        }
        _ => return Err(MemoServiceError::InvalidMemoTypeForValidation),
    };
    Ok(validated.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{account::AccountID, txo::TxoID},
        service::{account::AccountService, models::transaction_memo::TransactionMemo},
        test_utils::{
            add_block_with_tx_outs, create_test_txo_for_recipient_with_memo, get_test_ledger,
            manually_sync_account, setup_wallet_service, MOB,
        },
        util::b58::b58_encode_public_address,
    };
    use mc_account_keys::AccountKey;
    use mc_common::logger::{async_test_with_logger, Logger};
    use mc_transaction_core::{tokens::Mob, Amount, Token};
    use mc_transaction_extra::{
        AuthenticatedSenderMemo, AuthenticatedSenderWithPaymentIntentIdMemo,
        AuthenticatedSenderWithPaymentRequestIdMemo, DestinationMemo, SenderMemoCredential,
    };
    use mc_util_from_random::FromRandom;
    use rand::{rngs::StdRng, SeedableRng};

    const SUBADDRESS_INDEX: u64 = 3;

    struct Fixture {
        sender: AccountKey,
        recipient: AccountKey,
        tx_out_public_key: CompressedRistrettoPublic,
    }

    impl Fixture {
        fn new(rng: &mut StdRng) -> Self {
            Self {
                sender: AccountKey::random(rng),
                recipient: AccountKey::random(rng),
                tx_out_public_key: CompressedRistrettoPublic::from_random(rng),
            }
        }

        fn credential(&self) -> SenderMemoCredential {
            SenderMemoCredential::from(&self.sender)
        }

        fn recipient_view_public(&self) -> RistrettoPublic {
            *self
                .recipient
                .subaddress(SUBADDRESS_INDEX)
                .view_public_key()
        }

        /// The key a hardware wallet returns for the recipient subaddress.
        fn recipient_view_private(&self) -> RistrettoPrivate {
            self.recipient.subaddress_view_private(SUBADDRESS_INDEX)
        }

        fn validate(&self, memo: &MemoPayload) -> Result<bool, MemoServiceError> {
            validate_sender_memo_payload(
                memo,
                &self.sender.default_subaddress(),
                &self.recipient_view_private(),
                &self.tx_out_public_key,
            )
        }
    }

    #[test]
    fn test_validate_sender_memo_payload_all_sender_memo_types() {
        let mut rng: StdRng = SeedableRng::from_seed([7u8; 32]);
        let f = Fixture::new(&mut rng);
        let cred = f.credential();
        let view_public = f.recipient_view_public();

        let memos: Vec<MemoPayload> = vec![
            AuthenticatedSenderMemo::new(&cred, &view_public, &f.tx_out_public_key)
                .unwrap()
                .into(),
            AuthenticatedSenderWithPaymentRequestIdMemo::new(
                &cred,
                &view_public,
                &f.tx_out_public_key,
                17,
            )
            .unwrap()
            .into(),
            AuthenticatedSenderWithPaymentIntentIdMemo::new(
                &cred,
                &view_public,
                &f.tx_out_public_key,
                18,
            )
            .unwrap()
            .into(),
        ];

        for memo in &memos {
            assert!(f.validate(memo).unwrap());
        }
    }

    #[test]
    fn test_validate_sender_memo_payload_rejects_mismatches() {
        let mut rng: StdRng = SeedableRng::from_seed([8u8; 32]);
        let f = Fixture::new(&mut rng);
        let memo: MemoPayload = AuthenticatedSenderMemo::new(
            &f.credential(),
            &f.recipient_view_public(),
            &f.tx_out_public_key,
        )
        .unwrap()
        .into();

        // Wrong claimed sender address.
        let other = AccountKey::random(&mut rng);
        assert!(!validate_sender_memo_payload(
            &memo,
            &other.default_subaddress(),
            &f.recipient_view_private(),
            &f.tx_out_public_key,
        )
        .unwrap());

        // Wrong recipient subaddress view private key.
        assert!(!validate_sender_memo_payload(
            &memo,
            &f.sender.default_subaddress(),
            &f.recipient.subaddress_view_private(SUBADDRESS_INDEX + 1),
            &f.tx_out_public_key,
        )
        .unwrap());

        // Wrong tx out public key.
        assert!(!validate_sender_memo_payload(
            &memo,
            &f.sender.default_subaddress(),
            &f.recipient_view_private(),
            &CompressedRistrettoPublic::from_random(&mut rng),
        )
        .unwrap());
    }

    #[test]
    fn test_validate_sender_memo_payload_rejects_other_memo_types() {
        let mut rng: StdRng = SeedableRng::from_seed([9u8; 32]);
        let f = Fixture::new(&mut rng);

        let unused: MemoPayload = UnusedMemo.into();
        assert!(matches!(
            f.validate(&unused),
            Err(MemoServiceError::InvalidMemoTypeForValidation)
        ));

        let destination: MemoPayload =
            DestinationMemo::new((&f.recipient.default_subaddress()).into(), 100, 1)
                .unwrap()
                .into();
        assert!(matches!(
            f.validate(&destination),
            Err(MemoServiceError::InvalidMemoTypeForValidation)
        ));
    }

    #[test]
    fn test_check_subaddress_view_private() {
        let mut rng: StdRng = SeedableRng::from_seed([10u8; 32]);
        let account_key = AccountKey::random(&mut rng);
        let view_account_key = ViewAccountKey::from(&account_key);

        check_subaddress_view_private(
            &view_account_key,
            SUBADDRESS_INDEX,
            &account_key.subaddress_view_private(SUBADDRESS_INDEX),
        )
        .unwrap();

        // Right account, wrong subaddress.
        assert!(matches!(
            check_subaddress_view_private(
                &view_account_key,
                SUBADDRESS_INDEX,
                &account_key.subaddress_view_private(SUBADDRESS_INDEX + 1),
            ),
            Err(MemoServiceError::HardwareWallet(
                HardwareWalletServiceError::CredentialMismatch
            ))
        ));

        // A different device.
        let other = AccountKey::random(&mut rng);
        assert!(matches!(
            check_subaddress_view_private(
                &view_account_key,
                SUBADDRESS_INDEX,
                &other.subaddress_view_private(SUBADDRESS_INDEX),
            ),
            Err(MemoServiceError::HardwareWallet(
                HardwareWalletServiceError::CredentialMismatch
            ))
        ));
    }

    /// A txo sent by `account_key` to its own default subaddress, carrying an
    /// authenticated sender memo.
    fn self_sent_txo_with_sender_memo(
        account_key: &AccountKey,
        rng: &mut StdRng,
    ) -> (
        mc_transaction_core::tx::TxOut,
        mc_transaction_core::ring_signature::KeyImage,
    ) {
        create_test_txo_for_recipient_with_memo(
            account_key,
            0,
            Amount::new(MOB, Mob::ID),
            rng,
            TransactionMemo::RTH {
                subaddress_index: 0,
                sender_credentials_identify_as: account_key.default_subaddress(),
            },
        )
    }

    #[async_test_with_logger]
    async fn test_validate_sender_memo_local_account(logger: Logger) {
        let mut rng: StdRng = SeedableRng::from_seed([11u8; 32]);
        let mut ledger_db = get_test_ledger(5, &[], 12, &mut rng);
        let service = setup_wallet_service(ledger_db.clone(), None, logger.clone());

        let account = service
            .create_account(None, "".to_string(), "".to_string(), false)
            .unwrap();
        let account_key = account.account_key().unwrap();

        let (tx_out, key_image) = self_sent_txo_with_sender_memo(&account_key, &mut rng);
        add_block_with_tx_outs(
            &mut ledger_db,
            std::slice::from_ref(&tx_out),
            &[key_image],
            &mut rng,
        );
        manually_sync_account(
            &ledger_db,
            service.wallet_db.as_ref().unwrap(),
            &AccountID(account.id.clone()),
            &logger,
        );

        let txo_id = TxoID::from(&tx_out).to_string();
        let own_address = b58_encode_public_address(&account_key.default_subaddress()).unwrap();
        assert!(service
            .validate_sender_memo(&txo_id, &own_address)
            .await
            .unwrap());

        let other_address =
            b58_encode_public_address(&AccountKey::random(&mut rng).default_subaddress()).unwrap();
        assert!(!service
            .validate_sender_memo(&txo_id, &other_address)
            .await
            .unwrap());
    }

    #[async_test_with_logger]
    async fn test_validate_sender_memo_view_only_account_not_supported(logger: Logger) {
        let mut rng: StdRng = SeedableRng::from_seed([12u8; 32]);
        let mut ledger_db = get_test_ledger(5, &[], 12, &mut rng);
        let service = setup_wallet_service(ledger_db.clone(), None, logger.clone());

        let account_key = AccountKey::random(&mut rng);
        let view_account_key = ViewAccountKey::from(&account_key);
        let account = service
            .import_view_only_account(
                &(*view_account_key.view_private_key()).into(),
                &(*view_account_key.spend_public_key()).into(),
                None,
                None,
                None,
                false,
                false,
                None,
            )
            .unwrap();

        let (tx_out, key_image) = self_sent_txo_with_sender_memo(&account_key, &mut rng);
        add_block_with_tx_outs(
            &mut ledger_db,
            std::slice::from_ref(&tx_out),
            &[key_image],
            &mut rng,
        );
        manually_sync_account(
            &ledger_db,
            service.wallet_db.as_ref().unwrap(),
            &AccountID(account.id.clone()),
            &logger,
        );

        let txo_id = TxoID::from(&tx_out).to_string();
        let own_address = b58_encode_public_address(&account_key.default_subaddress()).unwrap();
        assert!(matches!(
            service.validate_sender_memo(&txo_id, &own_address).await,
            Err(MemoServiceError::ViewOnlyAccountNotSupported)
        ));
    }
}
