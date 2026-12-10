// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

#[cfg(feature = "semver")]
use crate::semver_compat::semver_compat_string;

use std::{future::Future, thread};

use crate::SingleInstanceCallback;
use tauri::{
    plugin::{self, TauriPlugin},
    AppHandle, Manager, RunEvent, Runtime,
};
use tokio::runtime::{Handle, RuntimeFlavor};
use zbus::{connection, interface, names::WellKnownName, Connection, ObjectPath};

// Keep the connection on Tauri's runtime when zbus uses Tokio.
fn block_on<F: Future + Send>(future: F) -> F::Output
where
    F::Output: Send,
{
    thread::scope(|scope| {
        let thread = scope.spawn(|| tauri::async_runtime::block_on(future));
        block_in_place(|| thread.join()).unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

fn block_in_place<T>(f: impl FnOnce() -> T) -> T {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

struct ConnectionHandle(Connection);

struct SingleInstanceDBus<R: Runtime> {
    callback: Box<SingleInstanceCallback<R>>,
    app_handle: AppHandle<R>,
}

#[interface(name = "org.SingleInstance.DBus")]
impl<R: Runtime> SingleInstanceDBus<R> {
    fn execute_callback(&mut self, argv: Vec<String>, cwd: String) {
        block_in_place(|| (self.callback)(&self.app_handle, argv, cwd));
    }
}

struct DBusName(WellKnownName<'static>);

pub fn init<R: Runtime>(
    callback: Box<SingleInstanceCallback<R>>,
    dbus_id: Option<String>,
) -> TauriPlugin<R> {
    plugin::Builder::new("single-instance")
        .setup(move |app, _api| {
            let mut dbus_name = dbus_id.unwrap_or_else(|| app.config().identifier.clone());
            dbus_name.push_str(".SingleInstance");

            #[cfg(feature = "semver")]
            {
                dbus_name.push('_');
                dbus_name.push_str(semver_compat_string(&app.package_info().version).as_str());
            }

            let mut dbus_path = dbus_name.replace('.', "/").replace('-', "_");
            if !dbus_path.starts_with('/') {
                dbus_path = format!("/{dbus_path}");
            }

            let single_instance_dbus = SingleInstanceDBus {
                callback,
                app_handle: app.clone(),
            };

            let name = WellKnownName::try_from(dbus_name)?;
            let path = ObjectPath::try_from(dbus_path)?;
            match block_on(
                connection::Builder::session()
                    .name(&name)
                    .replace_existing_names(false)
                    .allow_name_replacements(false)
                    .serve_at(&path, single_instance_dbus)
                    .build(),
            ) {
                Ok(connection) => {
                    app.manage(ConnectionHandle(connection));
                    app.manage(DBusName(name));
                }
                Err(zbus::Error::NameTaken) => {
                    block_on(async {
                        let connection = Connection::session().await?;
                        let args = std::env::args_os()
                            .map(|arg| arg.to_string_lossy().into_owned())
                            .collect::<Vec<_>>();
                        let cwd = std::env::current_dir().unwrap_or_default();
                        connection
                            .call_method(
                                Some(&name),
                                &path,
                                Some("org.SingleInstance.DBus"),
                                "ExecuteCallback",
                                &(args, cwd.to_string_lossy().as_ref()),
                            )
                            .await
                    })
                    .map_err(|error| {
                        format!("failed to forward arguments to the running instance: {error}")
                    })?;
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
                Err(error) => {
                    tracing::warn!("single-instance: D-Bus session bus unavailable: {error}");
                }
            }

            Ok(())
        })
        .on_event(move |app, event| {
            if let RunEvent::Exit = event {
                destroy(app);
            }
        })
        .build()
}

pub fn destroy<R: Runtime, M: Manager<R>>(manager: &M) {
    if let Some(connection) = manager.try_state::<ConnectionHandle>() {
        if let Some(dbus_name) = manager.try_state::<DBusName>().map(|name| name.0.clone()) {
            if let Err(error) = block_on(connection.0.release_name(dbus_name)) {
                tracing::warn!("single-instance: failed to release D-Bus name: {error}");
            }
        }
    }
}
