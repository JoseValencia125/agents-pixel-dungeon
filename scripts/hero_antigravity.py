#!/usr/bin/env python3
"""Draw Antigravity's hero, a white-robed floater with a four-colour sash,
in the existing 16px hero system (Pillow). It never touches the floor: the
robe ends in a point and the idle frames bob. Two idle and three work
frames; inserted before the generic hero, once.
"""
from pathlib import Path
from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
PATH = ROOT / 'Resources/Sprites/heroes/heroes.png'
PALETTE = {
    'k': (24, 20, 37, 255), 'w': (255, 255, 255, 255),
    'g': (192, 203, 220, 255), 'd': (139, 155, 180, 255),
    'f': (232, 183, 150, 255), 'r': (228, 59, 68, 255),
    'y': (254, 231, 97, 255), 'n': (99, 199, 77, 255),
    'b': (0, 153, 219, 255),
}
BODY = [
    '.....kkkkk......',
    '....kwwwwwk.....',
    '...kwwwwwwgk....',
    '...kwffffffk....',
    '...kwfkfkffk....',
    '...kwffffffk....',
    '....kgffffk.....',
    '...kwwwwwwgk....',
    '..kwwrwwwwwgk...',
    '..kwgwywwwgdk...',
    '..kwgwwnwwgdk...',
    '...kgwwwbgdk....',
    '....kgwwgdk.....',
    '.....kgdk.......',
    '......kk........',
]
ORB = ['.k.', 'kyk', '.k.']


def frame(rise=0, orb=None):
    out = Image.new('RGBA', (16, 16))
    for y, row in enumerate(BODY):
        assert len(row) == 16
        for x, color in enumerate(row):
            if color != '.':
                out.putpixel((x, y + 1 - rise), PALETTE[color])
    if orb is not None:
        ox, oy, core = orb
        for y, row in enumerate(ORB):
            for x, color in enumerate(row):
                if color != '.':
                    out.putpixel((ox + x, oy + y), PALETTE[core if color == 'y' else color])
    return out


def main():
    old = Image.open(PATH).convert('RGBA')
    assert old.size in [(48, 192), (48, 224)]
    sheet = Image.new('RGBA', (48, 224))
    sheet.paste(old.crop((0, 0, 48, 160)), (0, 0))
    sheet.paste(old.crop((0, old.height - 32, 48, old.height)), (0, 192))
    for row, frames in [(10, [frame(), frame(rise=1)]),
                        (11, [frame(orb=(12, 8, 'r')), frame(rise=1, orb=(13, 5, 'y')), frame(orb=(12, 2, 'b'))])]:
        for i, art in enumerate(frames):
            sheet.paste(art, (16 * i, 16 * row))
    sheet.save(PATH)
    sheet.crop((0, 160, 16, 176)).resize((96, 96), Image.Resampling.NEAREST).save(ROOT / 'docs/media/hero_antigravity.png')
    lineup = Image.new('RGBA', (132 * 7, 96))
    for i in range(7):
        portrait = sheet.crop((0, i * 32, 16, i * 32 + 16)).resize((96, 96), Image.Resampling.NEAREST)
        lineup.paste(portrait, (18 + 132 * i, 0))
    lineup.save(ROOT / 'docs/media/heroes.png')


if __name__ == '__main__':
    main()
