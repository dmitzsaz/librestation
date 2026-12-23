// Feed the offline "test_room" PCM from stdin. For real player PCMs always
// generate silence, even if a test signal was accidentally sent to stdin.
#include <alsa/asoundlib.h>
#include <stdint.h>

static void check(int result, const char *what) {
  if (result < 0) {
    fprintf(stderr, "%s: %s\n", what, snd_strerror(result));
    exit(1);
  }
}

int main(int argc, char **argv) {
  if (argc != 4) {
    fprintf(stderr, "usage: probe PCM RATE BITS\n");
    return 2;
  }
  int test = !strcmp(argv[1], "test_room");
  unsigned rate = atoi(argv[2]);
  int bits = atoi(argv[3]);
  if (bits != 16 && bits != 24 && bits != 32)
    return 2;
  unsigned width = bits / 4;
  snd_pcm_format_t format = bits == 32   ? SND_PCM_FORMAT_S32_LE
                            : bits == 24 ? SND_PCM_FORMAT_S24_3LE
                                         : SND_PCM_FORMAT_S16_LE;
  snd_pcm_t *pcm;
  check(snd_pcm_open(&pcm, argv[1], SND_PCM_STREAM_PLAYBACK, 0), "open");
  check(snd_pcm_set_params(pcm, format, SND_PCM_ACCESS_RW_INTERLEAVED, 2, rate,
                           1, 100000),
        "set_params");
  snd_output_t *output;
  check(snd_output_stdio_attach(&output, stderr, 0), "stdio");
  snd_pcm_dump(pcm, output);
  snd_output_close(output);
  int32_t data[480 * 2] = {0};
  for (int i = 0; test || i < 40; ++i) {
    size_t frames = test ? fread(data, width, 480, stdin) : 480;
    if (!frames)
      break;
    for (size_t pos = 0; pos < frames;) {
      snd_pcm_sframes_t n =
          snd_pcm_writei(pcm, (char *)data + pos * width, frames - pos);
      check(n, "write");
      if (!n)
        return 1;
      pos += n;
    }
    snd_pcm_sframes_t delay;
    check(snd_pcm_delay(pcm, &delay), "delay");
    if (test && i % 100 == 99) {
      puts("written");
      fflush(stdout);
    }
  }
  check(snd_pcm_drain(pcm), "drain");
  check(snd_pcm_close(pcm), "close");
  return 0;
}
