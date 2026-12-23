<p align="center">
  <img src="icon.svg" alt="LibreStation" width="128" height="128">
</p>

<h3 align="center">LibreStation</h3>

<p align="center">Открытая замена Quasar без зависимости от Яндекса.</p>

---

## Службы станции

| Процесс | Задача |
| --- | --- |
| `ls-maind` | Экран, кольцо, кнопки, громкость, микрофон и VQE, [таймеры и будильники](daemons/llmd/TIMERS.md) |
| `ambilightd` | Задняя подсветка |
| `mediad` | Реестр плееров, выбор активного источника, аудиофокус и маршрутизация музыкальных запросов |
| `tidal-adapter` | TIDAL Connect и поиск музыки |
| [`airplay-adapter`](daemons/airplay-adapter/AIRPLAY.md) | Приёмник AirPlay и управление сеансом |
| [`auvren-adapter`](daemons/auvren-adapter/AUVREN.md) | Локальный каталог, очередь и воспроизведение |
| [`llmd`](daemons/llmd/VOICE.md) | Активация по ключевому слову и голосовой диалог |
| [`ls-httpd`](daemons/httpd/HTTP.md) | API для приложений, по умолчанию на loopback |

Плеер подключается к `mediad.sock`, отправляет `player.register` со списком
команд `caps` и затем `player.update` с состоянием. Поле `handoff` задаёт
действие при переключении источника (`pause` или `stop`). При `transient: true`
плеер исчезает при разрыве соединения. Адаптер с каталогом указывает
`provider` и отвечает на `provider.request` через `provider.reply`.
Очередь принадлежит адаптеру. После переподключения он снова регистрирует
плеер и передаёт актуальное состояние.

## Сборка и проверка

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

При обновлении `deploy/install.sh` запускает `lsctl migrate` на самой станции
до установки недостающих конфигов. Затем нужно перезапустить службы.
Публичная модель и её манифест лежат в `deploy/wakeword/default/`.
Локальные веса, верификаторы и голосовые записи в репозиторий не входят.
