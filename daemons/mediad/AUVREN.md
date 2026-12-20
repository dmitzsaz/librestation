# Auvren Server в mediad

Добавьте в локальный конфиг mediad на станции адрес HTTP-сервера и включите аудиовыход.
Пример для TIDAL с поиском недостающих песен в Auvren

```json
{
  "mode": "device",
  "outputs": { "mixer": true, "audio": true },
  "music": {
    "default_provider": "tidal",
    "fallback_providers": ["auvren"],
    "auvren": { "url": "http://nas.local:8787", "pcm": "default" }
  }
}
```

Перезапустите mediad. Скрипт установки сохраняет существующий конфиг на станции.
Без блока `auvren` провайдер выключен. Для отдельной установки без TIDAL укажите
`"default_provider": "auvren"` и уберите `fallback_providers`.

```sh
lsctl mediad music.providers
lsctl mediad music.search '{"query":"исполнитель название","types":["track"]}'
lsctl mediad music.play '{"query":"исполнитель название","kind":"track","wait":"playing"}'
lsctl mediad music.search '{"provider":"auvren","query":"название альбома","limit":10}'
lsctl mediad music.play '{"provider":"auvren","query":"название песни"}'
lsctl mediad media.command '{"cmd":"pause"}'
lsctl mediad media.command '{"cmd":"play"}'
lsctl mediad media.command '{"cmd":"stop"}'
```

- Поиск и запуск песни по запросу без `provider` начинаются с основного сервиса.
  Если он вернул лишь похожие варианты, mediad ищет точное совпадение названия
  и исполнителя по порядку в `fallback_providers`. Если точного совпадения нет
  нигде, сохраняется первая непустая выдача. Сетевая ошибка основного сервиса
  завершает запрос. Явный `provider` и ссылки `ref` однозначно задают источник.
- Чтобы включить конкретную версию, передайте её `ref` из поиска в `music.play`.
  Данные трека по той же ссылке доступны через `music.get`. При переходе между
  страницами передавайте `provider` из первого ответа и `tracks.next_offset` как `offset`.
- Auvren поддерживает отдельные песни. Поиск учитывает название, исполнителя,
  альбом, варианты `alt_queries` и русское написание части латинских имён.
  При отсутствии названия используется имя файла. Пока говорит ассистент,
  плеер приостанавливается. После окончания песни воспроизведение останавливается.
- mediad запрашивает `/v1/library` по мере необходимости, хранит индекс в памяти
  и проверяет ETag. Поток идёт с `/v1/files/…` напрямую в декодер. Поддерживаются
  FLAC, M4A (ALAC и AAC), MP3, PCM WAV и Ogg Vorbis. Тексты и эмбеддинги не
  загружаются. В режиме `sim` поток декодируется без вывода звука.
