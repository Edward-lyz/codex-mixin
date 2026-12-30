//! Opt-in publishing state is private to this installation, outside portable exports.
use super::storage::{LockPurpose, lock_stored_config, stored_config_path};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    net::{IpAddr, SocketAddr},
};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Sharing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::provider::tunnel::Identity>,
    pub target: String,
    pub bind: Option<SocketAddr>,
    pub secret: uuid::Uuid,
}

impl Sharing {
    pub fn read() -> anyhow::Result<Option<Self>> {
        match fs::read(stored_config_path().with_added_extension("sharing.json")) {
            Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn enable(target: &str) -> anyhow::Result<(Self, bool)> {
        let path = stored_config_path();
        let _guard = lock_stored_config(&path, LockPurpose::Write)?;
        if let Some(old) = Self::read()? {
            ensure!(
                old.target == target,
                "stop the current share before changing its address"
            );
            return Ok((old, false));
        }
        let community = target == crate::provider::tunnel::COMMUNITY;
        let bind = if community {
            None
        } else if let Some(host) = target.strip_prefix("lan:") {
            let ip: IpAddr = host.parse()?;
            ensure!(
                lan_ips().contains(&ip),
                "choose a private address on this computer"
            );
            Some(SocketAddr::new(ip, 0))
        } else if target == "local" {
            Some(SocketAddr::from(([127, 0, 0, 1], 0)))
        } else {
            let url = crate::provider::remote::public_root(target)?;
            ensure!(
                url.path() == "/"
                    && url.scheme() == "http"
                    && url.host_str().is_some_and(|host| host
                        .trim_matches(['[', ']'])
                        .parse::<IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())),
                "use the encrypted community relay or a local loopback preview"
            );
            None
        };
        let share = Self {
            identity: community
                .then(crate::provider::tunnel::Identity::generate)
                .transpose()?,
            target: target.into(),
            bind,
            secret: uuid::Uuid::new_v4(),
        };
        crate::platform::write_owner_only(
            &path.with_added_extension("sharing.json"),
            &serde_json::to_vec(&share)?,
        )?;
        Ok((share, true))
    }

    // The actual listener stays bound while publishing its OS-assigned port.
    // Never resurrect a share stopped during startup.
    pub fn bound(&mut self, addr: SocketAddr) -> anyhow::Result<()> {
        if self.bind == Some(addr) {
            return Ok(());
        }
        let path = stored_config_path();
        let _guard = lock_stored_config(&path, LockPurpose::Write)?;
        ensure!(
            Self::read()?.as_ref() == Some(self),
            "share changed while binding"
        );
        self.bind = Some(addr);
        crate::platform::write_owner_only(
            &path.with_added_extension("sharing.json"),
            &serde_json::to_vec(self)?,
        )
    }

    pub fn disable(expected: Option<&Self>) -> anyhow::Result<()> {
        let path = stored_config_path();
        let _guard = lock_stored_config(&path, LockPurpose::Write)?;
        if let Some(current) = Self::read()?
            && expected.is_some_and(|e| e.secret == current.secret)
        {
            fs::remove_file(path.with_added_extension("sharing.json"))?;
            super::devices::history::remove_share(&route_id(current.secret))?;
        }
        Ok(())
    }

    pub fn root(&self) -> String {
        self.bind
            .map(|bind| format!("http://{bind}"))
            .unwrap_or_else(|| self.target.clone())
    }

    pub fn address(&self) -> String {
        if let Some(identity) = &self.identity {
            return crate::provider::tunnel::root(&identity.pin());
        }
        if self.target.starts_with("lan:") {
            return self.root();
        }
        format!("{}/r/{}", self.root(), route_id(self.secret))
    }

    // Only a live, connected publisher holds this lock. A leftover file is inert.
    pub fn ready(&self) -> bool {
        let Ok(file) = fs::File::open(stored_config_path().with_added_extension("sharing.live"))
        else {
            return false;
        };
        if !matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock)) {
            return false;
        }
        fs::read_to_string(stored_config_path().with_added_extension("sharing.url"))
            .is_ok_and(|text| text == self.address())
    }

    pub fn publish(&self) -> anyhow::Result<fs::File> {
        let path = stored_config_path();
        let live = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(path.with_added_extension("sharing.live"))?;
        live.try_lock().context("another gateway is publishing")?;
        crate::platform::write_owner_only(
            &path.with_added_extension("sharing.url"),
            self.address().as_bytes(),
        )?;
        Ok(live)
    }
}

pub(crate) fn route_id(secret: uuid::Uuid) -> String {
    // Public path is not the reconnect bearer. A peer cannot claim a route by its URL.
    URL_SAFE_NO_PAD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        secret.as_bytes(),
    ))
}

pub(crate) fn lan_ips() -> Vec<IpAddr> {
    let mut ips: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(if_addrs::Interface::is_oper_up)
        .map(|interface| interface.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v) => v.is_private(),
            IpAddr::V6(v) => v.is_unique_local(),
        })
        .collect();
    ips.sort_unstable();
    ips.dedup();
    ips
}
