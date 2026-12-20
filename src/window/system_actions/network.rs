use std::collections::HashMap;

use gtk::glib::variant::ObjectPath;

use super::*;

const SERVICE: &str = "org.freedesktop.NetworkManager";
const MANAGER: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";

async fn call(
    bus: &gio::DBusConnection,
    path: &str,
    interface: &str,
    method: &str,
    args: Option<&glib::Variant>,
) -> Result<glib::Variant, glib::Error> {
    let flags = match method {
        "CheckpointCreate" | "CheckpointRollback" => {
            gio::DBusCallFlags::ALLOW_INTERACTIVE_AUTHORIZATION
        }
        _ => gio::DBusCallFlags::NONE,
    };
    bus.call_future(
        Some(SERVICE),
        path,
        interface,
        method,
        args,
        None,
        flags,
        15_000,
    )
    .await
}

async fn active_devices(
    bus: &gio::DBusConnection,
    adapter: Option<&str>,
) -> Result<Vec<ObjectPath>, String> {
    let reply = call(bus, MANAGER, SERVICE, "GetDevices", None)
        .await
        .map_err(|error| error.to_string())?;
    let (paths,) = reply.get::<(Vec<ObjectPath>,)>().ok_or(crate::tr!(
        "Не удалось получить список устройств NetworkManager."
    ))?;
    let mut active = Vec::new();
    for path in paths {
        let reply = call(
            bus,
            &path,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            Some(&(DEVICE,).to_variant()),
        )
        .await
        .map_err(|error| error.to_string())?;
        let (properties,) = reply
            .get::<(HashMap<String, glib::Variant>,)>()
            .ok_or(crate::tr!(
                "Не удалось прочитать состояние устройства NetworkManager."
            ))?;
        let name = properties.get("Interface").and_then(|value| value.str());
        let matches = name.is_some_and(|name| name != "lo" && adapter.is_none_or(|a| a == name));
        if matches && properties.get("State").and_then(glib::Variant::get::<u32>) == Some(100) {
            active.push(path);
        }
    }
    Ok(active)
}

async fn rollback(bus: &gio::DBusConnection, checkpoint: &ObjectPath) -> Result<(), String> {
    let reply = call(
        bus,
        MANAGER,
        SERVICE,
        "CheckpointRollback",
        Some(&(checkpoint.clone(),).to_variant()),
    )
    .await
    .map_err(|error| error.to_string())?;
    let (results,) = reply.get::<(HashMap<String, u32>,)>().ok_or(crate::tr!(
        "Не удалось получить результат восстановления сети."
    ))?;
    if results.values().any(|result| *result != 0) {
        return Err(crate::tr!(
            "NetworkManager восстановил не все подключения. Проверьте настройки сети."
        )
        .into());
    }
    Ok(())
}

pub(super) fn disconnect(state: &Rc<Commander>, adapter: Option<String>, seconds: u32) {
    let state = Rc::clone(state);
    state.system_actions.running.set(1);
    glib::spawn_future_local(async move {
        let result = disconnect_with_checkpoint(&state, adapter.as_deref(), seconds).await;
        state.system_actions.running.set(0);
        if let Err(error) = result {
            state.show_error(crate::tr!("Временное отключение сети"), &error, true);
        }
    });
}

async fn disconnect_with_checkpoint(
    state: &Rc<Commander>,
    adapter: Option<&str>,
    seconds: u32,
) -> Result<(), String> {
    let bus = gio::bus_get_future(gio::BusType::System)
        .await
        .map_err(|error| error.to_string())?;
    let devices = active_devices(&bus, adapter).await?;
    if devices.is_empty() {
        return Err(crate::tr!("Нет активных подключений под управлением NetworkManager.").into());
    }
    // Measure from before the request so a delayed reply cannot extend the rollback window.
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds.into());
    let reply = call(
        &bus,
        MANAGER,
        SERVICE,
        "CheckpointCreate",
        Some(&(&devices, seconds, 0u32).to_variant()),
    )
    .await
    .map_err(|error| {
        crate::trf!(
            "NetworkManager не создал точку восстановления. {error}",
            error = error
        )
    })?;
    let (checkpoint,) = reply.get::<(ObjectPath,)>().ok_or(crate::tr!(
        "NetworkManager не вернул путь точки восстановления."
    ))?;
    let weak = Rc::downgrade(state);
    let timer =
        glib::timeout_add_local_once(Duration::from_secs(u64::from(seconds) + 1), move || {
            if let Some(state) = weak.upgrade() {
                state.system_actions.network_timer.take();
                state.system_actions.checkpoint.take();
                state.set_status(crate::tr!(
                    "Время отключения истекло. NetworkManager восстанавливает подключения."
                ));
            }
        });
    state.system_actions.network_timer.replace(Some(timer));
    state
        .system_actions
        .checkpoint
        .replace(Some((bus.clone(), checkpoint.clone())));
    for path in &devices {
        if std::time::Instant::now() >= deadline {
            break;
        }
        if let Err(error) = call(&bus, path, DEVICE, "Disconnect", None).await {
            if rollback(&bus, &checkpoint).await.is_ok() {
                clear(state);
            }
            return Err(error.to_string());
        }
    }
    if state.system_actions.checkpoint.borrow().is_some() {
        state.set_status(&crate::trf!(
            "NetworkManager восстановит подключение по таймеру ({seconds} с).",
            seconds = seconds
        ));
    }
    Ok(())
}

fn clear(state: &Commander) {
    if let Some(timer) = state.system_actions.network_timer.take() {
        timer.remove();
    }
    state.system_actions.checkpoint.take();
}

pub(super) fn restore(state: &Rc<Commander>) {
    let Some((bus, checkpoint)) = state.system_actions.checkpoint.borrow().clone() else {
        state.set_status(crate::tr!("Таймер отключения сети не запущен."));
        return;
    };
    let state = Rc::clone(state);
    state.system_actions.running.set(1);
    glib::spawn_future_local(async move {
        let result = rollback(&bus, &checkpoint).await;
        state.system_actions.running.set(0);
        match result {
            Ok(()) => {
                clear(&state);
                state.set_status(crate::tr!("Подключения восстановлены."));
            }
            Err(error) => state.show_error(crate::tr!("Восстановление сети"), &error, true),
        }
    });
}
