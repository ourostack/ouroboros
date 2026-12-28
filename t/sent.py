"""sent.py <guid> <text>: this Mac's person texts the agent. Prints when, in ms."""
import os, sqlite3, sys, time
sys.argv, (g,text)= [sys.argv[0]], sys.argv[1:]; c=sqlite3.connect(os.path.expanduser("~/Library/Messages/chat.db"),timeout=20); who="agent@example.test"
c.create_function("verify_chat",-1,lambda *x:None)
def ins(t,**k): return c.execute(f"insert into {t} ({','.join(k)}) values ({','.join('?'*len(k))})",list(k.values())).lastrowid
r=c.execute("select ROWID from chat where chat_identifier=?",(who,)).fetchone()
if not r:
    h=ins("handle",id=who,service="iMessage",uncanonicalized_id=who); ch=ins("chat",guid="iMessage;-;"+who,style=45,state=3,chat_identifier=who,service_name="iMessage",account_login="E:owner@example.test"); ins("chat_handle_join",chat_id=ch,handle_id=h)
else: ch=r[0]
ms=int(time.time()*1000)
if text:
    t=(ms-978307200000)*10**6; m=ins("message",guid=g,text=text,handle_id=0,service="iMessage",account="E:owner@example.test",date=t,date_delivered=t,is_from_me=1,is_sent=1,is_delivered=1,is_finished=1,is_read=1); ins("chat_message_join",chat_id=ch,message_id=m,message_date=t)
c.commit(); print(ms)
