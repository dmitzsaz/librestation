# AirPlay 2 на Orion

Выберите **LibreStation** в меню AirPlay на телефоне или компьютере в той же
Wi-Fi сети. На станции приёмник работает без пароля. Любой клиент с доступом
к нему по сети может начать воспроизведение. Включайте его в доверенной сети.
В Bonjour и ответе AirPlay `/info` станция указывает модель `AudioAccessory6,1`
для системной иконки полноразмерного HomePod второго поколения. Конкретный
значок выбирает iOS. Возможности приёмника по-прежнему определяет Shairport Sync.

За приём звука отвечает [Shairport Sync 5.8.2](https://github.com/mikebrady/shairport-sync/tree/5.8.2),
за синхронизацию часов по PTP отвечает [NQPTP 1.2.9](https://github.com/mikebrady/nqptp/tree/1.2.9).
Обоими процессами управляет `airplay-adapter`. Отдельные службы для них запускать не нужно.
При сбое любого процесса `airplay-adapter` запускает оба заново, чтобы приёмник
подключился к новой области общей памяти часов.

## Установка

На Orion нужен установленный пакет `tidal-station3 0.2.0`. Используются его
загрузчик musl, FFmpeg, сборка ALSA с совместимым `dmix`, PCM `speakers`,
шина D-Bus `/run/dbus/tidal_bus` и Avahi. Самой подписки TIDAL для AirPlay
не требуется. Сеть должна пропускать Bonjour/mDNS и соединения между
клиентами. Приёмник использует `wlan0`, TCP 7000 и динамические порты для
потоков. NQPTP нужны свободные UDP 319 и 320.

В первом запросе `SETUP` аудиосеанса приёмник выбирает источник часов PTP.
NQPTP начинает собирать отсчёты, пока отправитель настраивает поток.
В `timingPeerInfo` попадают только адреса интерфейса `general.interface`
(`wlan0` на Orion). Соединения только для управления не меняют источник часов.
Момент воспроизведения по-прежнему задаёт отправитель.

Из корня репозитория соберите `airplay-adapter` и пакет приёмника. Скрипт собирает
закреплённые версии из исходников в локальной Lima VM `tidal-build`
(Alpine 3.24, aarch64), как при сборке TIDAL Connect.

```sh
cargo zigbuild --locked --release --target aarch64-unknown-linux-gnu.2.36 -p airplay-adapter
deploy/airplay/build-orion.sh
deploy/airplay/install-runtime.sh -p 2222 -i ~/.ssh/station3_ed25519 root@station
```

Установщик проверяет SHA-256 распакованного tar-архива и запуск обеих
программ, затем переключает ссылку `/data/librestation/airplay`. Он сохраняет
конфигурацию, работающий процесс и прежнюю версию пакета. Для отката можно
вернуть ссылку на прежний каталог и восстановить соответствующий бинарник
`airplay-adapter` перед перезапуском. При обновлении установите обе части вместе.
Для единой громкости `airplay-adapter` проверяет свойство D-Bus `NativeVolume`
и получает команды телефона через сигнал `VolumeRequested`. Старый пакет
приёмника без этих изменений не подойдёт.

Полная установка через `deploy/install.sh` переносит старый раздел `airplay`
из конфига `mediad` в отдельный `/data/librestation/etc/airplay.json`.
При обновлении сохраняются прежние разрешения на звук и микшер.
Пример конфига для станции с разрешённым аудиовыходом

```json
{
  "mode": "device",
  "outputs": { "audio": true, "mixer": true },
  "enabled": true,
  "name": "LibreStation",
  "artwork_ip": "192.0.2.10"
}
```

Приёмник по умолчанию выключен. Для запуска нужны режим `device`,
`outputs.audio` и `enabled`. Включите `outputs.mixer` для плавного
приглушения. Имя в Bonjour занимает до 50 байт UTF-8, символ `%` запрещён.
Для показа обложек в Home Assistant укажите в `artwork_ip` адрес самой
станции в локальной сети. Без него HTTP-сервер слушает только `127.0.0.1`.
Картинка доступна по временному случайному пути на динамическом TCP-порту.
При замене обложки или отключении отправителя прежняя ссылка закрывается.

Служба управления остаётся доступной при выключенном приёмнике. Включение
и переименование выполняются без перезапуска других плееров. При смене имени
активная сессия AirPlay завершится.

```sh
cd /data/librestation
bin/lsctl airplay settings.set '{"airplay_enabled":true}'
bin/lsctl airplay airplay.status
tail -20 log/airplay-adapter.log
```

После запуска ожидаются `ready: true` и `session: null`. Если D-Bus или
Avahi ещё запускается, смотрите поле `error`. Попытки повторяются с
интервалом до 30 секунд. С Mac можно проверить объявление командой
`dns-sd -L LibreStation _airplay._tcp local.`.

## Проверка и управление

Запустите музыку на отправителе и проверьте `airplay.status`. В `session`
видны имя клиента, тип потока, состояние, громкость и позиция в миллисекундах.
Состав метаданных, обложка, прогресс и реакция на команды зависят от
отправителя. Событие `airplay.changed` имеет тот же формат, что и ответ
`airplay.status`.

```sh
bin/lsctl airplay airplay.status
bin/lsctl mediad media.status
bin/lsctl airplay airplay.volume '{"level":25}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"pause"}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"play"}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"next"}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"previous"}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"shuffle","on":true}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"repeat","mode":"one"}'
bin/lsctl mediad media.command '{"player":"airplay","cmd":"stop"}'
```

- Во время сеанса `airplay` участвует в выборе активного плеера, обработке
  кнопок, музыкальной индикации и фокусе ассистента. При старте AirPlay
  `mediad` ставит играющий TIDAL или Auvren на паузу. При переключении
  с играющего AirPlay на другой источник либо по `stop` сеанс закрывается.
- Очередью управляет отправитель. Для повтора доступны `off`, `one` и `all`.
  Перемотка выполняется на отправителе. AirPlay не добавляет каталог в
  `music.providers`.
- Ползунок AirPlay, `airplay.volume` (0–100) и слайдер на станции управляют
  одной громкостью `Master` через `maind`. При подключении телефон получает
  текущий уровень колонки. Ноль включает mute с сохранением прежнего уровня,
  ненулевое значение снимает mute. Изменения действуют и после отключения
  AirPlay, в том числе для других источников.
- Shairport Sync передаёт звук без дополнительного ослабления. Оставьте
  `ignore_volume_control = "yes"` в его конфиге. Ассистент временно приглушает
  поток через отдельный `LS Duck AirPlay Playback Volume`, сохраняя значение
  ползунка на телефоне.
- Для группового воспроизведения выберите несколько колонок на отправителе.
  Приёмник предназначен для аудио. Видео, зеркалирование экрана, Dolby Atmos
  и Hi-Res 96/192 кГц не поддерживаются.

## Как проверить Lossless

На Orion проверены Realtime ALAC 16 бит / 44,1 кГц и Buffered AAC и ALAC
(16 бит / 44,1 кГц и 24 бита / 48 кГц для ALAC). Кодек AirPlay выбирает
отправитель. Пометка Lossless в Apple Music относится к треку. При передаче
на колонку приложение может использовать AAC. Даже если станция получила
ALAC, по одному кодеку нельзя узнать, как отправитель подготовил звук.

Проверяйте формат во время воспроизведения, когда в `airplay.status` уже
видны `state: playing` и тип потока. На станции выполните

```sh
for property in SourceFormat OutputFormat; do
  DBUS_SYSTEM_BUS_ADDRESS=unix:path=/run/dbus/tidal_bus \
    dbus-send --system --print-reply --dest=org.gnome.ShairportSync.LibreStation \
    /org/gnome/ShairportSync org.freedesktop.DBus.Properties.Get \
    string:org.gnome.ShairportSync string:"$property"
done
```

Первый ответ показывает входной кодек. Например, `ALAC/48000/S24_LE/2`
означает приём стерео без потерь в 24 битах при 48 кГц. `AAC/48000/F24/2`
означает сжатие с потерями. Второй ответ показывает выход в штатный микшер
Orion, `48000/S16_LE/2`. Он ограничивает разрядность до 16 бит, а для
источников 44,1 кГц требуется пересчёт частоты.

До первого пакета Buffered ответ `/feedback` использует частоту из `sr`
или `audioFormat` запроса `SETUP`. Если оба поля не позволяют определить
частоту, приёмник подтверждает запрос без описания потока. После начала
декодирования приоритет имеет фактическая частота.

### Совместимость с iPhone

Оставьте `general.airplay_2_realtime_only = "off"` в `deploy/airplay/shairport-sync.conf`.
По умолчанию станция предлагает и Buffered, и Realtime. В экспериментальном
режиме `"on"` приёмник снимает бит 40 (SupportsBufferedAudio) в Bonjour и
`/info` и убирает `supportedFormats.bufferStream`. При этом отправитель
по-прежнему может запросить Buffered.

В AirPlay 2 отправитель указывает тип потока в `SETUP`. Для типа 96
Shairport Sync открывает UDP-порт Realtime, для типа 103 — TCP-порт Buffered.
Оба режима используют UDP для служебных сообщений, поэтому наличие UDP
само по себе не подтверждает передачу звука в ALAC.

Результаты проверок Apple Music на iPhone с LibreStation

| Объявление приёмника | Результат |
|---|---|
| Штатное, Realtime и Buffered | Трек с пометкой Lossless пришёл как Buffered `AAC/48000/F24/2`. |
| Скрыт Buffered | Телефон дважды выбрал Classic AirPlay и предложил ALAC 16 бит / 44,1 кГц. Shairport Sync отклонил `ANNOUNCE` с FairPlay до начала воспроизведения. |
| Сохранён бит 40, только ALAC в `supportedFormats` (`audioStream=0x40000`, `bufferStream=0x240000`) | На отдельном тестовом приёмнике iPhone дошёл до `SETPEERS`, затем Apple Music пропускала треки. За 27 секунд ни один аудиопорт не открылся. |

Тестовый отправитель с принудительным Realtime подтвердил приём ALAC 16 бит /
44,1 кГц. Выбор режима в Apple Music зависит от источника. См. также
[наблюдения автора Shairport Sync](https://github.com/mikebrady/shairport-sync/discussions/2007#discussioncomment-16123386)
и [проверку с Apple TV 4K и HomePod mini](https://github.com/mikebrady/shairport-sync/discussions/2208#discussioncomment-17205318).

Проверить оба ответа `/info` можно командой
`python3 deploy/airplay/test-info.py station mixed`. Замените `station` адресом
колонки. Для проверки экспериментального объявления укажите `realtime`.
