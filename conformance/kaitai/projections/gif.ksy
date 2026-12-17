meta: {id: gif_screen, endian: le}
seq:
  - {contents: GIF}
  - {id: version, type: str, encoding: ASCII, size: 3}
  - {id: screen_width, type: u2}
  - {id: screen_height, type: u2}
  - {id: flags, type: u1}
  - {id: bg_color_index, type: u1}
  - {id: pixel_aspect_ratio, type: u1}
