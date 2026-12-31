from PIL import Image, ImageDraw, ImageFont
import wave, math, struct
F="/System/Library/Fonts/Supplemental/Arial.ttf"; B="/System/Library/Fonts/Supplemental/Arial Bold.ttf"
def f(s,b=False): return ImageFont.truetype(B if b else F,s)
def new(w,h,c="white"): 
    i=Image.new("RGB",(w,h),c); return i,ImageDraw.Draw(i)
def ctr(d,x,y,t,s,c="black",b=False): d.text((x,y),t,font=f(s,b),fill=c,anchor="mm")
def save(i,n): i.quantize(64).save(n,optimize=True)

def buttons(odd,n):
    i,d=new(600,660)
    for k,name in enumerate(["Web","Android","iPhone"]):
        y=k*220; d.text((24,y+16),name,font=f(18),fill="#777")
        d.rectangle([20,y+44,580,y+204],fill="#f7f4ee")
        d.text((40,y+60),"Soda bread",font=f(24,True),fill="black"); d.text((40,y+94),"Baked this morning, £4",font=f(18),fill="#555")
        if odd and k==0:
            d.rectangle([40,y+136,560,y+184],fill="black"); ctr(d,300,y+160,"Order",20,"white",True)
        else:
            d.rounded_rectangle([40,y+136,150,y+184],24,fill="#2a63d6"); ctr(d,95,y+160,"Order",20,"white",True)
    save(i,n)
buttons(True,"buttons-odd.png"); buttons(False,"buttons.png")

def chart(vals,title,n,unit="Loaves"):
    i,d=new(700,420); ctr(d,350,32,title,24,b=True)
    m=max(vals)
    d.line([60,360,670,360],fill="#444",width=2)
    for k,(v,day) in enumerate(zip(vals,"Mon Tue Wed Thu Fri Sat Sun".split())):
        x=80+k*85; h=int(v/m*260)
        if v: d.rectangle([x,360-h,x+55,360],fill="#c9772b"); ctr(d,x+27,360-h-14,str(v),18)
        ctr(d,x+27,382,day,18)
    save(i,n)
chart([42,45,48,0,61,80,66],"Loaves sold last week","chart-odd.png")
chart([38,41,40,44,57,78,63],"Loaves sold last week","chart.png")

def boards(n):
    old=[("Sourdough","£5.20"),("Soda bread","£4.00"),("Lemon loaf","£3.80"),("Almond slice","£3.10"),("Cheese scone","£2.40")]
    new_=[("Sourdough","£5.50"),("Soda bread","£4.20"),("Lemon loaf","£4.00"),("Cheese scone","£2.60")]
    i,d=new(820,460,"#ece7dc")
    for x,t,l in [(20,"Old board",old),(420,"New board",new_)]:
        d.text((x+4,12),t,font=f(20),fill="#555"); d.rounded_rectangle([x,42,x+380,440],10,fill="#24332c")
        for k,(a,p) in enumerate(l):
            y=70+k*70; d.text((x+24,y),a,font=f(28),fill="white"); d.text((x+356,y),p,font=f(28),fill="#f4d58a",anchor="ra")
    save(i,n)
boards("boards-odd.png")

def poster(odd,n):
    i,d=new(560,740,"#fbf1df"); ctr(d,280,90,"BREAD TASTING",44,"#7a3b12",True)
    ctr(d,280,150,"Six breads, three butters",24)
    d.ellipse([170,200,390,420],fill="#c98a4b",outline="#8a5524",width=6)
    for k in range(3): d.line([220+k*45,240,250+k*45,380],fill="#8a5524",width=5)
    ctr(d,280,480,"Thursday 14 January, 6pm",30,b=True); ctr(d,280,530,"In the shop, 12 Mill Lane",26)
    if odd: ctr(d,280,600,"Tickets [PRICE] from Kit",26)
    else: ctr(d,280,600,"Tickets £8 from Kit",26)
    ctr(d,280,680,"Please tell us about allergies",20,"#555")
    save(i,n)
poster(True,"poster-odd.png"); poster(False,"poster.png")

rows=[("Dot","Sourdough",2),("Marek","Soda bread",1),("Ines","Lemon loaf",3),("Tom","Sourdough",1),("Frank","Cheese scone",6),("Asha","Soda bread",2),("Lena","Almond slice",4),("Piet","Sourdough",2)]
def csv(rs,n): open(n,"w").write("name,item,how many,collect\n"+"".join(f"{a},{b},{c},Saturday\n" for a,b,c in rs))
csv([(a,b,300 if a=="Ines" else c) for a,b,c in rows],"orders-odd.csv"); csv(rows,"orders.csv")

def pdf(lines,n):
    s="BT /F1 24 Tf 60 780 Td 30 TL "+" ".join(f"({l}) Tj T*" for l in lines)+" ET"
    s=s.encode("cp1252"); objs=[b"<< /Type /Catalog /Pages 2 0 R >>",b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
     b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>",
     b"<< /Length %d >>\nstream\n"%len(s)+s+b"\nendstream",b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"]
    o=b"%PDF-1.4\n"; off=[]
    for k,b in enumerate(objs,1): off.append(len(o)); o+=b"%d 0 obj\n"%k+b+b"\nendobj\n"
    x=len(o); o+=b"xref\n0 6\n0000000000 65535 f \n"+b"".join(b"%010d 00000 n \n"%q for q in off)+b"trailer << /Size 6 /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n"%x
    open(n,"wb").write(o)
P=["Harbor Bakery, prices for January 2027","","Sourdough            £5.50","Soda bread           £4.20","Lemon loaf           £4.00","Almond slice         £3.30","Cheese scone         £2.60","","Order at the counter or by phone: 01632 960 144"]
pdf(P,"prices.pdf"); pdf([l.replace("£4.20","£42.00") for l in P],"prices-odd.pdf")

def wav(sec,n,loud=True):
    r=4000; w=wave.open(n,"wb"); w.setnchannels(1); w.setsampwidth(1); w.setframerate(r)
    w.writeframes(bytes(int(128+(60*math.sin(2*math.pi*(220+40*((k//r)%5))*k/r) if loud else 0)) for k in range(int(sec*r)))); w.close()
wav(1.2,"song-odd.wav"); wav(24,"song.wav")

L="""Dear neighbours,

From Monday 18 January we open at 7am, an hour earlier than now. We still close at 3pm.

%s

Thank you for a lovely year.

Nora, Harbor Bakery
"""
open("letter-odd.txt","w").write(L%"The oven will be mended on [date, ask Kit], and the shop is shut that day.")
open("letter.txt","w").write(L%"The oven will be mended on Tuesday 12 January, and the shop is shut that day.")
