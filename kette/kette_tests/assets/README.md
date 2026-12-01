# UI text test assets

Generated with `msdf-atlas-gen` v1.4.0 and `NotoSansCJKsc-Regular.otf`
(Noto Sans CJK SC, SIL Open Font License 1.1).

Charset: ASCII + `你好世界中文测试汉字字体渲染`.

```
msdf-atlas-gen \
  -font NotoSansCJKsc-Regular.otf \
  -chars '[0x20,0x7E], "你好世界中文测试汉字字体渲染"' \
  -type msdf \
  -size 48 \
  -pxrange 4 \
  -format rgba \
  -imageout atlas.rgba \
  -json atlas.json \
  -yorigin top
```

`atlas.rgba` is RGBA8 with a 12-byte header (`RGBA`, width, height) followed by
`width * height * 4` bytes. `atlas.json` contains the glyph plane/atlas bounds
and font metrics.

The font is available at:
https://github.com/notofonts/noto-cjk
