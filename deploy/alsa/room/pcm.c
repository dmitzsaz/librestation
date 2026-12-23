// ALSA playback client for mediad's local, synchronous stereo PCM socket.
// All supported targets are little-endian. No DSP or hardware output here.
#include <alsa/pcm_external.h>
#include <stdint.h>
#include <sys/socket.h>
#include <sys/un.h>

typedef struct {
  snd_pcm_ioplug_t io;
  int fd;
  struct sockaddr_un address;
  uint8_t packet[4 + 1024 * 8];
} Client;

static int exchange(Client *p, const void *data, size_t size, uint32_t *delay) {
  const uint8_t *pos = data;
  while (size) {
    ssize_t n = send(p->fd, pos, size, MSG_NOSIGNAL);
    if (n < 0 && errno == EINTR)
      continue;
    if (n <= 0)
      return -EIO;
    pos += n;
    size -= n;
  }
  return recv(p->fd, delay, sizeof(*delay), MSG_WAITALL) == sizeof(*delay)
             ? 0
             : -EIO;
}
static int stop(snd_pcm_ioplug_t *io) {
  Client *p = io->private_data;
  if (p->fd >= 0)
    close(p->fd);
  p->fd = -1;
  return 0;
}
static int release(snd_pcm_ioplug_t *io) {
  stop(io);
  free(io->private_data);
  return 0;
}
static int prepare(snd_pcm_ioplug_t *io) {
  Client *p = io->private_data;
  stop(io);
  p->fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
  if (p->fd < 0)
    return -errno;
  struct timeval timeout = {.tv_sec = 2};
  if (setsockopt(p->fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) ||
      setsockopt(p->fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof timeout) ||
      connect(p->fd, (struct sockaddr *)&p->address, sizeof p->address)) {
    int rc = -errno;
    stop(io);
    return rc;
  }
  uint32_t hello[3] = {0, io->rate, snd_pcm_format_physical_width(io->format)},
           delay;
  memcpy(hello, "LSP1", 4);
  if (exchange(p, hello, sizeof hello, &delay) < 0) {
    stop(io);
    return -EIO;
  }
  io->poll_fd = p->fd;
  return snd_pcm_ioplug_reinit_status(io);
}
static int start(snd_pcm_ioplug_t *io) {
  Client *p = io->private_data;
  return p->fd >= 0 ? 0 : -EBADFD;
}
// Acknowledged frames have left this transport. The actual queued frames
// (including rate conversion) come from mediad via the delay callback.
static snd_pcm_sframes_t pointer(snd_pcm_ioplug_t *io) { return io->appl_ptr; }
static int delay(snd_pcm_ioplug_t *io, snd_pcm_sframes_t *result) {
  Client *p = io->private_data;
  uint32_t query = UINT32_MAX, frames = 0;
  if (p->fd >= 0 && exchange(p, &query, sizeof query, &frames) < 0)
    return -EIO;
  *result = frames;
  return 0;
}
static int drain(snd_pcm_ioplug_t *io) {
  Client *p = io->private_data;
  uint32_t end = 0, pending;
  return p->fd < 0 ? 0 : exchange(p, &end, sizeof end, &pending);
}
static snd_pcm_sframes_t transfer(snd_pcm_ioplug_t *io,
                                  const snd_pcm_channel_area_t *areas,
                                  snd_pcm_uframes_t offset,
                                  snd_pcm_uframes_t count) {
  Client *p = io->private_data;
  uint32_t n = count > 1024 ? 1024 : count, queued;
  size_t width = snd_pcm_format_physical_width(io->format) / 8;
  memcpy(p->packet, &n, 4);
  for (unsigned c = 0; c < 2; ++c) {
    const snd_pcm_channel_area_t *a = &areas[c];
    for (uint32_t i = 0; i < n; ++i) {
      const uint8_t *src =
          (const uint8_t *)a->addr + (a->first + (offset + i) * a->step) / 8;
      memcpy(p->packet + 4 + (i * 2 + c) * width, src, width);
    }
  }
  if (exchange(p, p->packet, 4 + n * 2 * width, &queued) < 0)
    return -EIO;
  return n;
}
static const snd_pcm_ioplug_callback_t callbacks = {.start = start,
                                                    .stop = stop,
                                                    .pointer = pointer,
                                                    .transfer = transfer,
                                                    .prepare = prepare,
                                                    .delay = delay,
                                                    .drain = drain,
                                                    .close = release};
SND_PCM_PLUGIN_DEFINE_FUNC(lsmusic) {
  (void)root;
  const char *path = "/run/librestation/music-pcm.sock";
  snd_config_t *entry;
  if (snd_config_search(conf, "socket", &entry) >= 0 &&
      snd_config_get_string(entry, &path) < 0)
    return -EINVAL;
  if (stream != SND_PCM_STREAM_PLAYBACK || path[0] != '/' ||
      strlen(path) >= sizeof(((struct sockaddr_un *)0)->sun_path))
    return -EINVAL;
  Client *p = calloc(1, sizeof *p);
  if (!p)
    return -ENOMEM;
  p->fd = -1;
  p->address.sun_family = AF_UNIX;
  strcpy(p->address.sun_path, path);
  p->io = (snd_pcm_ioplug_t){.version = SND_PCM_IOPLUG_VERSION,
                             .name = "LibreStation mediad",
                             .callback = &callbacks,
                             .private_data = p,
                             .poll_fd = -1,
                             .poll_events = POLLOUT,
                             .flags = SND_PCM_IOPLUG_FLAG_BOUNDARY_WA |
                                      SND_PCM_IOPLUG_FLAG_MONOTONIC};
  int err = snd_pcm_ioplug_create(&p->io, name, stream, mode);
  if (err < 0) {
    free(p);
    return err;
  }
  const unsigned access[] = {SND_PCM_ACCESS_RW_INTERLEAVED};
  const unsigned formats[] = {SND_PCM_FORMAT_S16_LE, SND_PCM_FORMAT_S24_3LE,
                              SND_PCM_FORMAT_S32_LE};
  if ((err = snd_pcm_ioplug_set_param_list(&p->io, SND_PCM_IOPLUG_HW_ACCESS, 1,
                                           access)) < 0 ||
      (err = snd_pcm_ioplug_set_param_list(&p->io, SND_PCM_IOPLUG_HW_FORMAT, 3,
                                           formats)) < 0 ||
      (err = snd_pcm_ioplug_set_param_minmax(&p->io, SND_PCM_IOPLUG_HW_CHANNELS,
                                             2, 2)) < 0 ||
      (err = snd_pcm_ioplug_set_param_minmax(&p->io, SND_PCM_IOPLUG_HW_RATE,
                                             8000, 192000)) < 0 ||
      (err = snd_pcm_ioplug_set_param_minmax(
           &p->io, SND_PCM_IOPLUG_HW_PERIOD_BYTES, 64, 262144)) < 0 ||
      (err = snd_pcm_ioplug_set_param_minmax(&p->io, SND_PCM_IOPLUG_HW_PERIODS,
                                             2, 64)) < 0) {
    snd_pcm_ioplug_delete(&p->io);
    return err;
  }
  *pcmp = p->io.pcm;
  return 0;
}
SND_PCM_PLUGIN_SYMBOL(lsmusic)
