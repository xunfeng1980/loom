meta: {id: bmp_header, endian: le}
seq:
  - {contents: BM}
  - {id: len_file, type: u4}
  - {id: reserved1, type: u2}
  - {id: reserved2, type: u2}
  - {id: ofs_bitmap, type: u4}
  - {id: len_header, type: u4, valid: 40}
  - {id: image_width, type: s4}
  - {id: image_height_raw, type: s4}
  - {id: num_planes, type: u2}
  - {id: bits_per_pixel, type: u2}
