#include "orion-setup.h"
#include <assert.h>
#include <stdio.h>

static void check_peer(void) {
  struct sockaddr_in v4 = {.sin_family = AF_INET};
  struct sockaddr_in6 v6 = {.sin6_family = AF_INET6};
  assert(inet_pton(AF_INET, "192.0.2.1", &v4.sin_addr) == 1);
  assert(inet_pton(AF_INET6, "2001:db8::1", &v6.sin6_addr) == 1);
  struct ifaddrs links[] = {
      {.ifa_name = "tailscale0", .ifa_flags = IFF_UP, .ifa_addr = (struct sockaddr *)&v4},
      {.ifa_name = "p2p0", .ifa_flags = IFF_UP, .ifa_addr = (struct sockaddr *)&v6},
      {.ifa_name = "wlan0", .ifa_flags = IFF_UP, .ifa_addr = (struct sockaddr *)&v4},
      {.ifa_name = "wlan0", .ifa_flags = IFF_UP, .ifa_addr = (struct sockaddr *)&v6},
      {.ifa_name = "wlan0", .ifa_addr = (struct sockaddr *)&v4},
      {.ifa_name = "wlan0", .ifa_flags = IFF_UP},
  };
  for (size_t i = 1; i < sizeof(links) / sizeof(*links); i++)
    links[i - 1].ifa_next = &links[i];

  plist_t peer = orion_timing_peer(links, "wlan0", "2001:db8::1");
  assert(peer);
  plist_t addresses = plist_dict_get_item(peer, "Addresses");
  assert(plist_array_get_size(addresses) == 2);
  assert(!plist_string_val_compare(plist_dict_get_item(peer, "ID"), "2001:db8::1"));
  assert(!plist_string_val_compare(plist_array_get_item(addresses, 0), "2001:db8::1"));
  assert(!plist_string_val_compare(plist_array_get_item(addresses, 1), "192.0.2.1"));
  plist_free(peer);
  assert(!orion_timing_peer(links, "missing", "192.0.2.1"));
}

static void check_rate(void) {
  plist_t stream = plist_new_dict();
  assert(orion_buffered_rate(stream, 0x40000) == 44100);
  assert(orion_buffered_rate(stream, 0x400000) == 44100);
  assert(orion_buffered_rate(stream, 0x200000) == 48000);
  assert(orion_buffered_rate(stream, 0x800000) == 48000);
  assert(orion_buffered_rate(stream, 0xC00000) == 0);
  plist_dict_set_item(stream, "sr", plist_new_uint(48000));
  assert(orion_buffered_rate(stream, 0x400000) == 48000);
  plist_dict_set_item(stream, "sr", plist_new_real(44100));
  assert(orion_buffered_rate(stream, 0x800000) == 44100);
  plist_dict_set_item(stream, "sr", plist_new_uint(0));
  assert(orion_buffered_rate(stream, 0x800000) == 48000);
  plist_dict_set_item(stream, "sr", plist_new_string("invalid"));
  assert(orion_buffered_rate(stream, 0) == 0);
  plist_free(stream);
}

int main(void) {
  check_peer();
  check_rate();
  puts("Orion AirPlay SETUP tests passed");
  return 0;
}
