"""Rebuild the 28-page presentation companion design-brief.pdf from design-report.md.

Python 3.10+, PyMuPDF 1.27.2.3. Run python build_report.py from this
directory. Uses the local regular and bold Microsoft YaHei fonts on Windows.
On other systems set REPORT_FONT and REPORT_BOLD to CJK TTF/TTC files.
Fonts, source code, Git archives and test images are not fetched by this script.
Each second-level heading begins a page. The contents page and PDF outlines
use these headings. Check the Markdown page numbers when adding a page.
"""
import os
import re
from pathlib import Path
from functools import lru_cache
import fitz

HERE = Path(__file__).resolve().parent
PROJECT = 'https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/'
CODE = '8c7db1957dd056c141322cb84e442fb6de1c8753'
DATA = '688946f87d2d0259f22eae5abd2e564e305a1b0d'
REBUILD = 'e7cdcb8cf17ef5cd20bd7a5d2127915d699cbcb6'
ARCHIVE = '45280383f94065582852dc60e76a3d6157a27469'
W,H,L = 595,842,44
WIDTH = W-2*L
FONT_DIR = Path(os.getenv('SystemRoot',''))/'Fonts'
FILES = {'Text':os.getenv('REPORT_FONT',str(FONT_DIR/'msyh.ttc')),
         'Bold':os.getenv('REPORT_BOLD',str(FONT_DIR/'msyhbd.ttc'))}
FONTS = {k:fitz.Font(fontfile=v) for k,v in FILES.items()}
FONTS['cour'] = fitz.Font('cour')
NAVY,BLUE,INK,SLATE,PURPLE = '122957','1A4FC1','1D2E49','485F80','5745B8'
RULE,PALE,WHITE = 'CEDAF0','F0F5FF','FFFFFF'
URL_PATTERN = r'\[([^\]]+)\]\(([^)]+)\)'
R = fitz.Rect


def pdf_url(ref):
    if ref.startswith('https://'):
        return ref
    if ref.startswith('../../'):
        kind = 'tree' if ref.endswith('/') else 'blob'
        return f'{PROJECT}{kind}/{CODE}/{ref[6:].rstrip("/")}'
    if ref == 'review-4528038.md':
        ref = 'design-report.md'
    rev = ARCHIVE
    if ref.startswith('p0/'):
        rev = REBUILD if ref.startswith(('p0/rebuild/', 'p0/README.md', 'p0/verify.py')) else DATA
    return f'{PROJECT}blob/{rev}/docs/contest/{ref}'


@lru_cache(None)
def rgb(hexcode):
    return tuple(v/255 for v in bytes.fromhex(hexcode))


@lru_cache(32000)
def length(s,font='Text'):
    return FONTS[font].text_length(s,fontsize=1)


def wrap(s,w,size,font='Text'):
    current = ''
    lines = []
    units = re.findall(r"[a-zA-Z0-9_./%+*-]+|.",s)
    for unit in units:
        if length(current+unit,font)*size>w and current:
            if unit in '、，。！？：）】》”]%)' or current[-1] in '（【《“':
                if len(current)>1:
                    lines.append(current[:-1].rstrip())
                    current=current[-1]
            else:
                lines.append(current.rstrip())
                current=''
        current=(current+unit).lstrip()
    if current:
        lines.append(current.rstrip())
    return lines


def line(p,x,y,r,b,c=RULE,wt=.6):
    p.draw_line((x,y),(r,b),color=rgb(c),width=wt)


def box(p,x,y,w,h,c):
    p.draw_rect(R(x,y,x+w,y+h),color=None,fill=rgb(c))


def put(p,x,y,s,z=11,c=INK,f='Text',align='left'):
    d=length(s,f)*z
    x-=d if align=='right' else d/2 if align=='center' else 0
    if x<0 or x+d>W+1:
        raise ValueError(f'Text falls outside page {p.number+1}: {s}')
    p.insert_text((x,y),s,fontsize=z,fontname=f,color=rgb(c))
    return R(x,y-z,x+d,y+z*.32)


def link(p,area,ref):
    if isinstance(ref,int):
        spec=dict(kind=fitz.LINK_GOTO,page=ref,to=fitz.Point(0,0))
    else:
        spec=dict(kind=fitz.LINK_URI,uri=pdf_url(ref))
    p.insert_link({'from':area,**spec})


def references(p,links,y,dark=False,anchors=None):
    c='D8E5FF' if dark else BLUE
    sz=min(9.25,(WIDTH-(len(links)-1)*17)/sum(length(t) for t,u in links))
    x=L
    for t,u in links:
        a=put(p,x,y,t,sz,c)
        link(p,a,anchors[u] if u.startswith('#') else u)
        line(p,x,y+3,a.x1,y+3,'5778C7' if dark else 'AEC3F0',.5)
        x=a.x1+17


def cover(p,raw):
    title,event,meta,refs=raw.strip().split('\n\n')
    box(p,0,0,W,H,'0D2050')
    box(p,L,51,33,3,'98B9FF')
    put(p,L,81,event,11,'D8E6FF','Bold')
    put(p,L,176,'AlvenXOS',55,WHITE,'Bold')
    put(p,L,226,title.split(' ',2)[-1],25,WHITE,'Bold')
    put(p,L,267,meta.split(' · ')[0],16,'BCD4FF')
    # Stacked address planes, bus tracks and a regular array of contact pads.
    def pos(x,y,z):
        return (W/2+(x-y)*1.30,490+(x+y)*.54+z)
    def plane(coords,fill,stroke,weight=.65):
        p.draw_polyline(coords+[coords[0]],color=rgb(stroke),fill=rgb(fill),width=weight)
    for j in range(-9,10):
        for a,b in [(0,1),(1,0)]:
            l,r=pos(-96*a+j*10*b,-96*b+j*10*a,83),pos(96*a+j*10*b,96*b+j*10*a,83)
            line(p,*l,*r,'25417F',.55)
    for k in range(-4,5):
        for side in [-1,1]:
            pts=[pos(side*75,k*16,14),pos(side*108,k*16,14),pos(side*124,k*16-16*side,14)]
            p.draw_polyline(pts,color=rgb('5785DA'),width=.8,closePath=False)
            p.draw_circle(pts[-1],2.1,color=None,fill=rgb('A9C6FF'))
    for z,fc,edge in [(55,'172F73','527ACA'),(6,'183E9D','73A1FF'),(-46,'1E55D0','9EC2FF')]:
        def tile(a,b,t,radius):
            return [pos(a+i*radius,b+j*radius,t) for i,j in [(-1,-1),(1,-1),(1,1),(-1,1)]]
        h=tile(0,0,z,76)
        for i in (1,2):
            plane([h[i],h[i+1],(h[i+1][0],h[i+1][1]+10),(h[i][0],h[i][1]+10)],'16357F',edge)
        plane(h,fc,edge,1)
    for i in range(-4,5):
        for j in range(-4,5):
            col='ADC9FF' if abs(i)<3 and abs(j)<3 else '5288ED'
            if i==j or i+j==0:
                col='F1F5FF'
            plane(tile(i*15,j*15,-46,5.3),col,col,.2)
    line(p,L,690,W-L,690,'3A5C9E')
    put(p,L,724,'源码版本    '+CODE[:7],13,WHITE,'Bold')
    put(p,W-L,724,meta.split(' · ')[1],12,'C3D8FF','Text','right')
    references(p,re.findall(URL_PATTERN,refs),780,True)
    link(p,put(p,W-L,780,'目录   >',10,WHITE,'Bold','right'),3)


def contents(p,heads):
    y=124
    for i,heading in enumerate(heads):
        if i in (0,3):
            continue
        sub=bool(re.match(r'\d+\.',heading))
        name=re.split(r'[　 ]',heading,maxsplit=1)
        if sub:
            z,dy=9.9,21.5
        else:
            z,dy=11.4,27
            line(p,L,y-3,W-L,y-3)
        y+=dy
        if len(name)>1:
            put(p,L+5,y-9,name[0],z,BLUE if not sub else PURPLE,'Bold' if not sub else 'Text')
        put(p,L+(64 if sub else 49),y-9,name[-1],z,INK if sub else NAVY,'Text' if sub else 'Bold')
        put(p,W-L-6,y-9,str(i+1),z,SLATE,'Text','right')
        link(p,R(L,y-dy-2,W-L,y-4),i)
    put(p,L,780,'选择章节可跳页。页眉返回目录，页脚链接打开相应版本的代码和记录。',9.4,SLATE)


@lru_cache(None)
def diagram(name):
    # Keep the archived diagrams intact. Clip their historic title band
    # only on this page and supply the current chapter's own numbered caption.
    src=fitz.Pixmap(str(HERE/name))
    bounds=fitz.IRect(0,195,src.width,src.height)
    img=fitz.Pixmap(src.colorspace,bounds,src.alpha)
    img.copy(src,bounds)
    return img.tobytes('png'),img.height/img.width


def layout(p,idx,blocks,s):
    # Layout once without drawing, then place all blocks at the fitted size.
    y=116
    for block in blocks:
        if block.startswith('### '):
            y+=21*s
            if p is not None:
                put(p,L,y,block[4:],14.3*s,BLUE,'Bold')
            y+=8*s
        elif block.startswith('!['):
            title,path=re.search(URL_PATTERN,block).groups()
            img,aspect=diagram(path)
            h=min(302,WIDTH*aspect)*min(s,1)
            w=h/aspect
            if p is not None:
                p.insert_image(R((W-w)/2,y+4,(W+w)/2,y+4+h),stream=img)
                put(p,W/2,y+h+19*s,title,9.25*s,SLATE,'Text','center')
            y+=h+30*s
        elif block.startswith('|'):
            rows=[[c.strip() for c in row.strip('|').split('|')] for row in block.splitlines()]
            del rows[1]
            fractions={
                '模块':[.18,.56,.26], '操作':[.19,.37,.44],
                '记录':[.29,.36,.35], '对照':[.31,.69],'页面状态':[.29,.71],
                '检查位置':[.23,.77],'观察点':[.31,.69],'试验动作':[.43,.57],
                '提交':[.17,.40,.43],'平台与目录':[.19,.20,.15,.15,.15,.16],
                'LTP 程序':[.262,.18,.558],'代号':[.12,.25,.63],
                'A 的 RV64 记录':[.24,.38,.38],'组件与版本':[.265,.408,.327],
                '负责人':[.221,.396,.383],'需要回答的问题':[.37,.63],
                '测试目录':[.24,.17,.18,.18,.23], '入口':[.18,.20,.20,.42],
                '龙芯 1 ms 档':[.23,.2,.2,.2,.17],
            }.get(rows[0][0],[1/len(rows[0])]*len(rows[0]))
            widths=[q*WIDTH for q in fractions]
            y+=5*s
            for rn,row in enumerate(rows):
                z=(10.6 if rn else 10.15)*s
                face='Text' if rn else 'Bold'
                z=min(z,z,*( (w-14)/length(tok,face) for c,w in zip(row,widths) for tok in re.findall(r'[A-Za-z0-9_.+-]+',c) ))
                lines=[wrap(c,w-14,z,face) for c,w in zip(row,widths)]
                step=z*1.46
                ht=max(map(len,lines))*step+10.3*s
                if p is not None:
                    box(p,L,y,WIDTH,ht,NAVY if not rn else ('EFF4FD' if rn%2 else 'F9FAFF'))
                    x=L
                    for col,(items,w) in enumerate(zip(lines,widths)):
                        for j,v in enumerate(items):
                            put(p,x+7,y+ht/2+(j-(len(items)-1)/2)*step+z*.36,v,z,
                                (NAVY if not col else INK) if rn else WHITE,face)
                        x+=w
                y+=ht
            if p is not None: line(p,L,y,W-L,y)
            y+=10*s
        elif block.startswith(chr(96)*3):
            lines=block.splitlines()[1:-1]
            z=min(10.15*s,(WIDTH-24)/max(length(x,'cour') for x in lines))
            ht=(len(lines)*16.5+19)*s
            if p is not None:
                box(p,L,y+4,WIDTH,ht,'102853')
                for j,t in enumerate(lines):
                    put(p,L+12,y+(24+16.5*j)*s,t,z,WHITE,'cour')
            y+=ht+16*s
        else:
            quote=block.startswith('> ')
            z=(11 if quote else 11.65)*s
            inset=14 if quote else 0
            lines=wrap((block[2:] if quote else block).replace(chr(96),''),WIDTH-2*inset,z)
            step=(18 if quote else 19.75)*s
            if quote:
                if p is not None:
                    box(p,L,y+2,WIDTH,len(lines)*step+17*s,PALE)
                    box(p,L,y+2,2.5,len(lines)*step+17*s,BLUE)
                y+=11*s
            for t in lines:
                if p is not None:
                    put(p,L+inset,y+z*1.28,t,z,NAVY if quote else INK)
                y+=step
            y+=(19 if quote else 9)*s
    return y



def main():
    raw=(HERE/'design-report.md').read_text(encoding='utf-8').strip()
    chunks=re.split(r'^## ',raw,flags=re.M)
    heads=['AlvenXOS']+[b.splitlines()[0] for b in chunks[1:]]
    anchors={'#'+re.sub(r'[.、，]','',t.replace('　','-').replace(' ','-')).lower():i for i,t in enumerate(heads)}
    doc=fitz.open()
    for _ in chunks:
        doc.new_page(width=W,height=H)
    outline=[]
    contents_pages=[int(v) for v in re.findall(r'(?m)^\| \[.*?\]\(#[^)]+\) \| (\d+) \|$',raw)]
    if contents_pages != [n for n in range(2,len(chunks)+1) if n!=4]:
        raise ValueError('Check the PDF page column in the Markdown contents.')
    for i,chunk in enumerate(chunks):
        p=doc[i]
        for k,path in FILES.items():
            p.insert_font(fontname=k,fontfile=path)
        if not i:
            cover(p,chunk)
            continue
        head=heads[i]
        level=2 if re.match(r'\d+\.',head) else 1
        outline.append([level,head,i+1])
        put(p,L,35,'AlvenXOS',12,BLUE,'Bold')
        put(p,L+82,35,'双架构操作系统内核设计',9.25,SLATE)
        link(p,put(p,W-L,35,'目录    /    '+str(i+1).zfill(2),9.6,BLUE,'Bold','right'),3)
        line(p,L,48,W-L,48)
        title=re.split(r'[　 ]',head,maxsplit=1)
        x=L
        if len(title)==2:
            x=put(p,x,92,title[0],21.5,BLUE,'Bold').x1+13
        put(p,x,92,title[-1],21.5,NAVY,'Bold')
        if head=='目录':
            contents(p,heads)
        else:
            blocks=re.split(r'\n\n+',chunk.strip())[1:]
            ref=blocks.pop()
            assert ref.startswith('**查阅**'),(head,ref)
            s=1.06
            while layout(None,i,blocks,s)>766 and s>.78:
                s-=.01
            bottom=layout(p,i,blocks,s)
            print(i+1,round(s,2),int(bottom),head)
            if bottom>771:
                raise ValueError('Content does not fit on page '+str(i+1))
            references(p,re.findall(URL_PATTERN,ref),783,anchors=anchors)
        line(p,L,798,W-L,798)
        put(p,L,817,'RISC-V  64     /     LoongArch64',8.5,SLATE)
        put(p,W-L,817,'AlvenXOS     /     '+str(i+1).zfill(2)+'   –   '+str(len(chunks)),8.5,SLATE,'Text','right')
    doc.set_toc(outline)
    doc.set_metadata({'title':chunks[0].splitlines()[0][2:],
                      'author':'AlvenXOS','subject':'华东区域赛 · OS 原理赛道 · 内核实现方向'})
    doc.subset_fonts()
    doc.save(str(HERE/'design-brief.pdf'),garbage=4,deflate=True)
    doc.close()


if __name__ == '__main__':
    main()
