// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use secp256k1::{
    Message, SecretKey,
    constants::{COMPACT_SIGNATURE_SIZE, SECRET_KEY_SIZE},
};
use sha3::{Digest, Keccak256};
use zeroize::ZeroizeOnDrop;

use crate::common::enums::LighterDeployment;

const ADDRESS_BYTES: usize = 20;

#[derive(Clone)]
pub(crate) struct EcdsaPrivateKey {
    key: SecretKey,
    deployment: LighterDeployment,
}

impl EcdsaPrivateKey {
    pub(crate) fn from_bytes(
        bytes: [u8; SECRET_KEY_SIZE],
        deployment: LighterDeployment,
    ) -> anyhow::Result<Self> {
        let key = SecretKey::from_secret_bytes(bytes).map_err(|_| {
            anyhow::anyhow!("Lighter ECDSA API secret must be a valid secp256k1 scalar")
        })?;

        Ok(Self { key, deployment })
    }

    pub(crate) const fn deployment(&self) -> LighterDeployment {
        self.deployment
    }

    pub(crate) fn sign(&self, message: &[u8]) -> [u8; COMPACT_SIGNATURE_SIZE] {
        let mut digest = Keccak256::new();
        digest.update(b"\x19Ethereum Signed Message:\n");
        digest.update(message.len().to_string());
        digest.update(message);
        let digest = Message::from_digest(digest.finalize().into());
        self.key.sign_ecdsa(digest).serialize_compact()
    }

    pub(crate) fn address(&self) -> [u8; ADDRESS_BYTES] {
        let domain: &[u8] = match self.deployment {
            LighterDeployment::Lighter => b"LIGHTER_L2_ECDSA_V1",
            LighterDeployment::Robinhood => b"LIGHTER_RH_ECDSA_V1",
        };

        let public_key = self.key.public_key();
        let uncompressed = public_key.serialize_uncompressed();
        let mut hash = Keccak256::new();
        hash.update(domain);
        hash.update(&uncompressed[1..]);
        let digest = hash.finalize();
        let mut address = [0; ADDRESS_BYTES];
        address.copy_from_slice(&digest[digest.len() - ADDRESS_BYTES..]);
        address
    }
}

impl Drop for EcdsaPrivateKey {
    fn drop(&mut self) {
        self.key.non_secure_erase();
    }
}

impl ZeroizeOnDrop for EcdsaPrivateKey {}
