// Copyright (c) 2025 Ant Group
//
// SPDX-License-Identifier: Apache-2.0 or MIT
//

use zbus::Connection;

use crate::systemd::dbus::systemd_manager_proxy::ManagerProxy as SystemManager;

/// Runs `call` against systemd's manager on a new system bus connection.
///
/// zbus 6 has no blocking API, so the connection is opened, used and dropped
/// inside one `zbus::block_on`, which drives it on the calling thread. `call`
/// must not enter `zbus::block_on` again.
pub(crate) fn with_systemd_manager<T, E>(
    call: impl AsyncFnOnce(SystemManager<'static>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<zbus::Error>,
{
    zbus::block_on(async {
        let connection = Connection::system().await?;
        let proxy = SystemManager::new(&connection).await?;
        call(proxy).await
    })
}
