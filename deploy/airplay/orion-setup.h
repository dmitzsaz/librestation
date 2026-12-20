#pragma once

#include <arpa/inet.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <plist/plist.h>
#include <stdint.h>
#include <string.h>

// The PTP group needs the receiver's Wi-Fi addresses in both IP families.
// Put the RTSP address first when present and use it as the peer ID.
static plist_t orion_timing_peer(const struct ifaddrs *list, const char *interface,
                                 const char *local_ip) {
  plist_t addresses = plist_new_array();
  for (const struct ifaddrs *it = list; it; it = it->ifa_next) {
    if (!it->ifa_addr || !(it->ifa_flags & IFF_UP) || strcmp(it->ifa_name, interface) != 0)
      continue;

    const int family = it->ifa_addr->sa_family;
    const void *ip;
    if (family == AF_INET)
      ip = &((const struct sockaddr_in *)it->ifa_addr)->sin_addr;
    else if (family == AF_INET6)
      ip = &((const struct sockaddr_in6 *)it->ifa_addr)->sin6_addr;
    else
      continue;

    char buf[INET6_ADDRSTRLEN];
    if (!inet_ntop(family, ip, buf, sizeof(buf)))
      continue;
    if (plist_array_get_size(addresses) && strcmp(buf, local_ip) == 0)
      plist_array_insert_item(addresses, plist_new_string(buf), 0);
    else
      plist_array_append_item(addresses, plist_new_string(buf));
  }

  if (!plist_array_get_size(addresses)) {
    plist_free(addresses);
    return NULL;
  }
  plist_t peer = plist_new_dict();
  plist_dict_set_item(peer, "ID", plist_copy(plist_array_get_item(addresses, 0)));
  plist_dict_set_item(peer, "Addresses", addresses);
  return peer;
}

// The buffered decoder uses input_rate == 0 to bootstrap from the first RTP
// packet. Keep the sender's SETUP hint separate, including after format changes.
static uint32_t orion_buffered_rate(plist_t stream, uint64_t format) {
  plist_t sr = plist_dict_get_item(stream, "sr");
  if (sr) {
    double rate = 0;
    if (plist_get_node_type(sr) == PLIST_REAL) {
      plist_get_real_val(sr, &rate);
    } else if (plist_get_node_type(sr) == PLIST_UINT) {
      uint64_t value = 0;
      plist_get_uint_val(sr, &value);
      rate = value;
    }
    if (rate == 44100 || rate == 48000)
      return (uint32_t)rate;
  }
  // audioFormat selects a single bit of the bufferStream mask in /info.
  switch (format) {
  case 0x40000:  // ALAC
  case 0x400000: // AAC
    return 44100;
  case 0x200000: // ALAC
  case 0x800000: // AAC
  case 0x8000000000ULL:
  case 0x10000000000ULL:
    return 48000;
  default:
    return 0;
  }
}
