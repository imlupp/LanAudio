from PIL import Image, ImageDraw

S = 1024
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))

# Vertical blue gradient.
top = (7, 20, 38)
bottom = (21, 101, 192)
grad = Image.new("RGBA", (S, S))
px = grad.load()
for y in range(S):
    t = y / (S - 1)
    r = round(top[0] + (bottom[0] - top[0]) * t)
    g = round(top[1] + (bottom[1] - top[1]) * t)
    b = round(top[2] + (bottom[2] - top[2]) * t)
    for x in range(S):
        px[x, y] = (r, g, b, 255)

# Rounded-square mask, with a little breathing room.
mask = Image.new("L", (S, S), 0)
md = ImageDraw.Draw(mask)
md.rounded_rectangle((40, 40, S - 40, S - 40), radius=210, fill=255)
img.paste(grad, (0, 0), mask)

# Soft top highlight.
highlight = Image.new("RGBA", (S, S), (0, 0, 0, 0))
hd = ImageDraw.Draw(highlight)
hd.ellipse((-260, -520, S + 260, 500), fill=(255, 255, 255, 20))
img = Image.alpha_composite(img, Image.composite(highlight, Image.new("RGBA", (S, S), (0, 0, 0, 0)), mask))

d = ImageDraw.Draw(img)

# Speaker body and cone.
white = (255, 255, 255, 255)
d.rounded_rectangle((190, 412, 360, 612), radius=28, fill=white)
d.polygon([(350, 418), (520, 300), (520, 724), (350, 606)], fill=white)

# Sound waves.
for radius, width, alpha in ((150, 48, 255), (258, 44, 225), (366, 40, 185)):
    box = (540 - radius, 512 - radius, 540 + radius, 512 + radius)
    d.arc(box, start=-55, end=55, fill=(255, 255, 255, alpha), width=width)

# Subtle rim for contrast on light taskbars.
rim = Image.new("RGBA", (S, S), (0, 0, 0, 0))
rd = ImageDraw.Draw(rim)
rd.rounded_rectangle((40, 40, S - 40, S - 40), radius=210, outline=(120, 210, 255, 90), width=8)
img = Image.alpha_composite(img, rim)

img.save("assets/LanAudio.png")
img.resize((256, 256), Image.Resampling.LANCZOS).save("assets/LanAudio-256.png")
img.resize((64, 64), Image.Resampling.LANCZOS).save("assets/LanAudio-64.png")
img.resize((32, 32), Image.Resampling.LANCZOS).save("assets/LanAudio-32.png")
img.resize((16, 16), Image.Resampling.LANCZOS).save("assets/LanAudio-16.png")

img.save("assets/LanAudio.ico", format="ICO", sizes=[(16, 16), (20, 20), (24, 24), (32, 32), (40, 40), (48, 48), (64, 64), (128, 128), (256, 256)])
