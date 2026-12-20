# AirPlay 2 в mediad на Orion

Выберите **LibreStation** в меню AirPlay на телефоне или компьютере в той же
Wi-Fi сети. На станции приёмник работает без пароля. Любой клиент с доступом
к нему по сети может начать воспроизведение. Включайте его в доверенной сети.
В Bonjour и ответе AirPlay `/info` станция указывает модель `AudioAccessory6,1`
для системной иконки полноразмерного HomePod второго поколения. Конкретный
значок выбирает iOS. Возможности приёмника по-прежнему определяет Shairport Sync.

За приём звука отвечает [Shairport Sync 5.8.2](https://github.com/mikebrady/shairport-sync/tree/5.8.2),
за синхронизацию часов по PTP отвечает [NQPTP 1.2.9](https://github.com/mikebrady/nqptp/tree/1.2.9).
Обоими процессами управляет `mediad`. Отдельные службы для них запускать не нужно.
При сбое любого процесса `mediad` запускает оба заново, чтобы приёмник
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

Из корня репозитория соберите `mediad` и пакет приёмника. Скрипт собирает
закреплённые версии из исходников в локальной Lima VM `tidal-build`
(Alpine 3.24, aarch64), как при сборке TIDAL Connect.

```sh
cargo zigbuild --locked --release --target aarch64-unknown-linux-gnu.2.36 -p mediad
deploy/airplay/build-orion.sh
deploy/airplay/install-runtime.sh -p 2222 -i ~/.ssh/station3_ed25519 root@station
```

Установщик проверяет SHA-256 распакованного tar-архива и запуск обеих
программ, затем переключает ссылку `/data/librestation/airplay`. Он сохраняет
конфигурацию, работающий процесс и прежнюю версию пакета. Для отката можно
вернуть ссылку на прежний каталог и восстановить соответствующий бинарник
`mediad` перед перезапуском. При обновлении установите обе части вместе.
Для единой громкости `mediad` проверяет свойство D-Bus `NativeVolume`
и получает команды телефона через сигнал `VolumeRequested`. Старый пакет
приёмника без этих изменений не подойдёт.

При полной установке бинарник `mediad` копирует `deploy/install.sh` после
сборки всего рабочего пространства. Для обновления только `mediad` на
действующей станции можно выполнить следующие команды с компьютера.
Замените `station` именем или адресом колонки.

```sh
bin=target/aarch64-unknown-linux-gnu/release/mediad
sum=$(shasum -a 256 "$bin" | cut -d' ' -f1)
ssh -p 2222 -i ~/.ssh/station3_ed25519 root@station "set -eu
  cd /data/librestation
  umask 077
  backup=\$(mktemp -d var/pre-airplay.XXXXXX)
  cp -p bin/mediad etc/mediad.json \"\$backup/\"
  echo \"\$backup\"
  cat > bin/mediad.new
  echo '$sum  bin/mediad.new' | sha256sum -c -
  chmod 755 bin/mediad.new
  mv -f bin/mediad.new bin/mediad" < "$bin"
```

Внесите изменения в существующий `/data/librestation/etc/mediad.json`,
сохранив раздел `music` и прочие локальные настройки.

```json
{
  "mode": "device",
  "outputs": { "audio": true, "mixer": true },
  "airplay": {
    "enabled": true,
    "name": "LibreStation",
    "artwork_ip": "192.0.2.10"
  }
}
```

Приёмник по умолчанию выключен. Для запуска нужны режим `device`,
`outputs.audio` и `airplay.enabled`. Включите `outputs.mixer` для плавного
приглушения. Имя в Bonjour занимает до 50 байт UTF-8, символ `%` запрещён.
Для показа обложек в Home Assistant укажите в `artwork_ip` адрес самой
станции в локальной сети. Без него HTTP-сервер слушает только `127.0.0.1`.
Картинка доступна по временному случайному пути на динамическом TCP-порту.
При замене обложки или отключении отправителя прежняя ссылка закрывается.

Когда станция свободна, перезапустите `mediad` на колонке под штатным
супервизором. Для отключения AirPlay установите `airplay.enabled` в `false`
и повторите перезапуск.

```sh
cd /data/librestation
kill -TERM "$(pidof mediad)"
sleep 3
bin/lsctl mediad airplay.status
tail -20 log/mediad.log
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
bin/lsctl mediad airplay.status
bin/lsctl mediad media.status
bin/lsctl mediad airplay.volume '{"level":25}'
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
на колонку приложение может использовать AAC.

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
