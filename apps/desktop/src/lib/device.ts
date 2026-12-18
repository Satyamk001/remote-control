/**
 * Normalize a device ID for display. New peers register a short handle like
 * "0039-2A6B"; legacy peers may still advertise a full 64-char hex public key,
 * which gets shortened to the same XXXX-XXXX form.
 */
export function formatDeviceId(id: string): string {
  if (!id) return "";
  const upper = id.toUpperCase();
  if (/^[0-9A-F]{64}$/.test(upper)) {
    return `${upper.slice(0, 4)}-${upper.slice(4, 8)}`;
  }
  if (id.length <= 14) return id;
  return `${id.slice(0, 8)}…${id.slice(-4)}`;
}
